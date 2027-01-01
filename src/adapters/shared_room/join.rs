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
//! read, pull or post. The confirmation comes as a run of `join_result` frames, each one page
//! of the join's causal past beside the join entry, so a room of any size within the room
//! bounds can be joined: the invitee stages the pages in memory, and when every cause of every
//! staged entry is staged the join is verified on a scratch set before anything is written.
//! Only then is the room created from the genesis, bound to the accepting session, and filled
//! with the proof in causal order. A restart in the middle loses only the staged pages: the
//! answer is asked again and the inviter sends the run again. Nothing past the proof is sent
//! before the join: the rest of the record comes by catch-up, as a member.
//!
//! The record is read before the book, always: a join in it answers every question about its
//! invite, whatever a clock or a terms change says after it. An invitee does not wait for ever:
//! a card ends 24 hours after its receipt, an acceptance 24 hours after it was signed (this
//! host's boot clock), and the operator may [`RoomJoin::withdraw`] a waiting answer at once. An
//! answer that ended that way and is confirmed anyway is not entered: this host signs its own
//! `leave` for that membership and sends it to the inviter, and never holds the room. The
//! invite frame carries genesis and the invite entry and nothing else of the record; the proof
//! pages come only with a join that is in the record.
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

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

use super::admission::{PermitScope, RoomPermit};
use super::binding::{bound_room, check_session, scan};
use super::fold::{EntryStatus, InviteState, MemberState, Phase, VerifiedSet, VoidReason, fold};
use super::invites::{
    BookError, Deadline, InviteBook, InviteRefusal, InviteVoid, Lapse, MAX_SENT, ReceivedState,
    SentState, StoredAnswer, StoredHand, StoredReceived, StoredRoster, StoredSent, StoredTerms,
    VoidHand,
};
use super::link::{Backoff, RoomLink, SendError};
use super::local::{RoomHost, RoomRefusal, Touched};
use super::object::{
    Actor, Budget, EntryHash, FeedKey, GenesisBody, Hash32, InviteBody, JoinBody, MemberDescriptor,
    ObjectError, RefusalReason, RefusedBody, RoomId, SignedAcceptance, Terms, UnsignedAcceptance,
    UnsignedEntry, VerifiedEntry, sign_acceptance, sign_entry, verify_entry,
};
use super::profile::{Kind, MAX_ROOM_BYTES, MAX_ROOM_ENTRIES, Profile};
use super::store::{Draft, RoomStore, StoreError};
use super::sync::{push_pages, stored_rooms};
use super::wire::{
    self, Answer, ChangedTerms, DeclineReason, Invite, JoinOutcome, JoinRefusal, LinkRefusal,
    MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, ObjectBytes, RoomOp, RoomReply, RoomRequest, RosterLine,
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

/// How often the daemon's loop looks while there is work.
const TICK: Duration = Duration::from_secs(1);
/// How often it looks at the switch while rooms are off. It does nothing else.
const OFF_LOOK: Duration = Duration::from_secs(10);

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
    /// Tell the inviter this host does not enter the room its late join opened: the signed
    /// `leave`.
    Leave(EntryHash),
    /// Hand the invitee of the join `.0` this host wrote, and the record voided, the entry that
    /// voided it and what it rests on.
    Hand(EntryHash),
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
    /// The other host's rustain is too old for the room.
    OlderRustain,
}

#[derive(Default)]
struct Retry {
    backoff: Backoff,
    next: Option<Instant>,
    inflight: bool,
}

/// What an answer to an invite is replied to with, besides the plain acceptance.
enum Reply {
    /// The join was refused: one frame says so.
    Refused(JoinRefusal),
    /// The join `join` is in the record: its proof goes in pages. `fresh` is set when this call
    /// appended it, and the other members are told.
    Proof {
        join: EntryHash,
        fresh: Option<EntryHash>,
    },
}

/// The right to run the proof of one invite: held while its pages go out, released on drop.
struct Run {
    runs: Arc<Mutex<HashSet<EntryHash>>>,
    invite: EntryHash,
}

impl Run {
    fn claim(runs: &Arc<Mutex<HashSet<EntryHash>>>, invite: EntryHash) -> Option<Self> {
        runs.lock().insert(invite).then(|| Self {
            runs: Arc::clone(runs),
            invite,
        })
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.runs.lock().remove(&self.invite);
    }
}

/// What the answer to an invite settled to, judged inside one room transaction.
enum Decided {
    Joined {
        join: EntryHash,
        /// This call appended the join.
        fresh: bool,
    },
    Refused(JoinRefusal),
    /// The same invite, answered with a different acceptance than the one it joined with.
    Mismatch,
    /// The record gives no reason the closed sets can name (the invitee is a member already,
    /// the acceptance is not by the invited key, the invite was used, the creator's feed
    /// forked): nothing is signed and no reason is told.
    Barred,
}

/// What a `join_result` frame did on the invitee's host.
enum Landing {
    /// Nothing changed: a refusal was recorded, or the join landed already.
    Settled,
    /// A page of the proof was kept; the proof is not whole yet.
    Staged,
    /// The join came after the answer was withdrawn or expired: the signed `leave` is kept
    /// and goes to the inviter.
    Leaving,
    /// The proof was whole and verified, and the room now exists here.
    Landed,
}

/// The proof of one join as its pages arrive: kept in memory and written nowhere until it is
/// whole and the join verifies.
struct Stage {
    join: VerifiedEntry,
    entries: HashMap<EntryHash, VerifiedEntry>,
    bytes: u64,
    /// Causes of the join and of staged entries that are not staged yet, the genesis aside.
    missing: HashSet<EntryHash>,
    genesis: EntryHash,
}

impl Stage {
    fn new(join: VerifiedEntry, genesis: EntryHash) -> Self {
        let mut stage = Self {
            join,
            entries: HashMap::new(),
            bytes: 0,
            missing: HashSet::new(),
            genesis,
        };
        let join = stage.join.clone();
        stage.note_causes(&join);
        stage
    }

    fn note_causes(&mut self, entry: &VerifiedEntry) {
        let head = entry.entry();
        for cause in head.prev.iter().chain(head.deps.iter()) {
            if *cause != self.genesis && !self.entries.contains_key(cause) {
                self.missing.insert(*cause);
            }
        }
    }

    fn add(&mut self, entry: VerifiedEntry) {
        let hash = entry.hash();
        if self.entries.contains_key(&hash) {
            return;
        }
        self.bytes += entry.bytes().len() as u64;
        self.missing.remove(&hash);
        self.note_causes(&entry);
        self.entries.insert(hash, entry);
    }

    /// Whether the staged proof is past what a room may hold.
    fn over(&self) -> bool {
        self.entries.len() as u64 > MAX_ROOM_ENTRIES || self.bytes > MAX_ROOM_BYTES
    }

    fn whole(&self) -> bool {
        self.missing.is_empty()
    }
}

/// `entries` with every entry after its causes (lowest hash first among the ready ones): the
/// order a store takes them without parking any.
fn causal_order(mut entries: HashMap<EntryHash, VerifiedEntry>) -> Vec<VerifiedEntry> {
    let mut blocked: HashMap<EntryHash, usize> = HashMap::new();
    let mut effects: HashMap<EntryHash, Vec<EntryHash>> = HashMap::new();
    let mut ready = BinaryHeap::new();
    for (hash, entry) in &entries {
        let head = entry.entry();
        let causes: HashSet<EntryHash> = head
            .prev
            .iter()
            .chain(head.deps.iter())
            .filter(|cause| entries.contains_key(cause))
            .copied()
            .collect();
        if causes.is_empty() {
            ready.push(Reverse(*hash));
        } else {
            blocked.insert(*hash, causes.len());
            for cause in causes {
                effects.entry(cause).or_default().push(*hash);
            }
        }
    }
    let mut ordered = Vec::with_capacity(entries.len());
    while let Some(Reverse(hash)) = ready.pop() {
        if let Some(entry) = entries.remove(&hash) {
            ordered.push(entry);
        }
        for next in effects.remove(&hash).unwrap_or_default() {
            if let Some(count) = blocked.get_mut(&next) {
                *count -= 1;
                if *count == 0 {
                    blocked.remove(&next);
                    ready.push(Reverse(next));
                }
            }
        }
    }
    ordered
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
    /// The proofs being received, by invite.
    staging: Mutex<HashMap<EntryHash, Stage>>,
    /// Whether anything may still need a retry or a review; cleared by a review that finds none.
    active: AtomicBool,
    /// Counts every write that makes work: a review that began before one cannot clear
    /// `active` on a book it read before.
    writes: AtomicU64,
    /// The invites whose proof is going out now: a second answer to one of them starts nothing.
    runs: Arc<Mutex<HashSet<EntryHash>>>,
    /// The invites whose proof is being stored on this host right now.
    landings: Arc<Mutex<HashSet<EntryHash>>>,
    /// Wakes the daemon's loop when work appears, and when this half is dropped.
    wake: Arc<Notify>,
    /// The rooms whose record a review looks at when it changes.
    interest: Mutex<Interest>,
    /// Rooms that changed and that no review has looked at yet.
    pending: Mutex<Touched>,
    tasks: TaskTracker,
}

/// The rooms in which a change of the record can void something this host is owed a look at.
#[derive(Default)]
struct Interest {
    /// Rooms in which this host wrote a join: a later entry can void it.
    authored: HashSet<RoomId>,
    /// Rooms of a card this host holds as joined: a later entry can void the join.
    cards: HashSet<RoomId>,
}

impl Drop for RoomJoin {
    fn drop(&mut self) {
        // The loop holds this half weakly and sleeps on the notification: wake it to end.
        self.wake.notify_one();
    }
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

/// The entry the record voids `join` by, when the fold names one: what the invitee's own copy,
/// which holds the join's past and nothing after it, cannot see.
///
/// A join lost to the room's capacity (`RoomFull`, `TooManyMemberships`) has no such entry: the
/// fold names none, because what voids it is every join that came before it. The entry this
/// host signed to say so (`refused`, AD-2805, D-183) stands in for it: it cites every head this
/// host held when it was written, so its causal past holds the joins that filled the room, and
/// the invitee's own fold, given that past, finds the same verdict.
fn invalidator(store: &RoomStore, join: &EntryHash) -> Option<EntryHash> {
    match store.projected().status(join)? {
        EntryStatus::Void(found) => found
            .by
            .or_else(|| capacity_lost(found.reason).then(|| capacity_refusal(store, join))?),
        EntryStatus::Valid => None,
    }
}

fn capacity_lost(reason: VoidReason) -> bool {
    matches!(
        reason,
        VoidReason::RoomFull | VoidReason::TooManyMemberships
    )
}

/// Whether the record voids `join` for the room's capacity now and its author has not said so.
fn unrefused_loss(store: &RoomStore, join: &EntryHash) -> bool {
    matches!(
        store.projected().status(join),
        Some(EntryStatus::Void(lost)) if lost.by.is_none() && capacity_lost(lost.reason)
    ) && capacity_refusal(store, join).is_none()
}

/// The `refused` entry the author of `join` signed for it, whether or not the fold counts it.
fn capacity_refusal(store: &RoomStore, join: &EntryHash) -> Option<EntryHash> {
    let author = store.set().get(join)?.entry().author.clone();
    store
        .set()
        .iter()
        .filter(|entry| entry.entry().kind == Kind::Refused && entry.entry().author == author)
        .find(|entry| {
            RefusedBody::from_value(&entry.entry().body)
                .is_ok_and(|body| body.target == *join && body.reason == RefusalReason::RoomFull)
        })
        .map(|entry| entry.hash())
}

/// The invite of a join `local` wrote for `invitee` that the record voids by a named entry, if
/// there is one: what routes the hand-over to an invitee that is no member.
pub(super) fn voided_invite_for(
    store: &RoomStore,
    local: &PeerId,
    invitee: &PeerId,
) -> Option<EntryHash> {
    store
        .set()
        .iter()
        .filter(|entry| entry.entry().kind == Kind::Join && entry.entry().author == *local)
        .find_map(|entry| {
            let body = JoinBody::from_verified(&entry.entry().body).ok()?;
            (body.acceptance.joiner == *invitee && invalidator(store, &entry.hash()).is_some())
                .then_some(body.acceptance.invite)
        })
}

/// A join this host wrote that the record voids by a named entry.
struct Voided {
    join: EntryHash,
    by: EntryHash,
    invite: EntryHash,
    joiner: PeerId,
}

/// What one look at a room finds of what a change of its record can concern this host with.
struct Seen {
    /// This host wrote a join in it.
    authored: bool,
    /// This host is a current member of it.
    member: bool,
    voided: Vec<Voided>,
    /// Joins this host wrote that the room's capacity voided and that it has not said so for.
    unrefused: Vec<EntryHash>,
    version: u16,
}

fn seen(store: &RoomStore, me: &PeerId) -> Seen {
    let mut found = Seen {
        authored: false,
        member: store.projected().current_member(me).is_some(),
        voided: Vec::new(),
        unrefused: Vec::new(),
        version: store.projection().version(),
    };
    for entry in store.set().iter() {
        if entry.entry().kind != Kind::Join || entry.entry().author != *me {
            continue;
        }
        let Ok(body) = JoinBody::from_verified(&entry.entry().body) else {
            continue;
        };
        found.authored = true;
        if unrefused_loss(store, &entry.hash()) {
            found.unrefused.push(entry.hash());
        }
        if let Some(by) = invalidator(store, &entry.hash()) {
            found.voided.push(Voided {
                join: entry.hash(),
                by,
                invite: body.acceptance.invite,
                joiner: body.acceptance.joiner,
            });
        }
    }
    found
}

/// What the invitee of the voided join `join` lacks to void it too: the invalidator after
/// everything it rests on that the join's own proof did not carry, in pushes of one page each.
/// `None` while the record does not void the join by a named entry.
fn void_pushes(store: &RoomStore, join: &EntryHash) -> Option<(EntryHash, Vec<Vec<ObjectBytes>>)> {
    let by = invalidator(store, join)?;
    let ending = store.set().get(&by)?;
    let known: HashSet<EntryHash> = past(store, join)
        .iter()
        .map(|held| held.hash())
        .chain(std::iter::once(*join))
        .collect();
    if known.contains(&by) {
        return Some((by, Vec::new()));
    }
    Some((
        by,
        push_pages(store, ending, |entry| known.contains(&entry.hash())),
    ))
}

/// What confirms the join entry `join` of this copy, in the order its pages go: the whole
/// causal past of it, the genesis aside. Hashes only: a page is read when it is sent.
fn proof_plan(store: &RoomStore, join: &EntryHash) -> Option<Vec<EntryHash>> {
    store.set().get(join)?;
    Some(past(store, join).iter().map(|held| held.hash()).collect())
}

/// The page of `join_result` that starts at `plan[at]`: the join beside as much of the plan as
/// fits one frame, and where the next page starts. The invitee knows the run is whole when
/// every cause of what it holds is held.
fn proof_page(
    store: &RoomStore,
    join: &EntryHash,
    plan: &[EntryHash],
    at: usize,
) -> Option<(JoinOutcome, usize)> {
    let entry = store.set().get(join)?;
    let join_object = ObjectBytes::entry(entry.bytes().to_vec()).ok()?;
    let mut left = MAX_PAGE_BYTES.saturating_sub(entry.bytes().len());
    let mut closure = Vec::new();
    let mut next = at;
    for hash in plan.get(at..)? {
        let held = store.set().get(hash)?;
        let size = held.bytes().len();
        if closure.len() == MAX_PAGE_OBJECTS || (size > left && !closure.is_empty()) {
            break;
        }
        closure.push(ObjectBytes::entry(held.bytes().to_vec()).ok()?);
        left = left.saturating_sub(size);
        next += 1;
    }
    Some((
        JoinOutcome::Joined {
            join: join_object,
            closure,
        },
        next,
    ))
}

/// Whether `inviter` may have signed the invite of a room of `version` whose creator signed the
/// genesis: in a profile with one authority holder only the creator, otherwise the role's proof
/// is the join the invitee gets.
pub(super) fn inviter_may_sign(version: u16, inviter: &PeerId, creator: &PeerId) -> bool {
    Profile::for_genesis(version).is_ok_and(|profile| profile.has(Kind::CoopAppoint))
        || inviter == creator
}

/// How the card names the inviter: the creator's own declaration when the creator invites, and,
/// when a co-operator does, the labels its roster line carries (the roster is display text, as
/// the declaration is) over the creator's remaining declaration.
fn inviter_of(
    creator: &MemberDescriptor,
    genesis: &VerifiedEntry,
    from: &PeerId,
    invite: &Invite,
) -> MemberDescriptor {
    if genesis.entry().author == *from {
        return creator.clone();
    }
    match invite.roster.iter().find(|line| line.peer == *from) {
        Some(line) => MemberDescriptor {
            agent_name: line.agent_name.clone(),
            operator_label: line.operator_label.clone(),
            ..creator.clone()
        },
        None => creator.clone(),
    }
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
    Some(RoomRequest {
        version: projection.version(),
        room: *projection.room(),
        to: body.invitee,
        op: RoomOp::Invite(Box::new(Invite {
            genesis,
            // Genesis and the invite entry are the whole proof of a version 1 invite, which the
            // creator signs. Nothing of the record goes to a peer that has not joined.
            closure: Vec::new(),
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
        // The signed set has no lifetime-cap reason; the closest it names is a full room.
        JoinRefusal::RoomFull | JoinRefusal::TooManyMemberships => Some(RefusalReason::RoomFull),
        JoinRefusal::NotAuthority => Some(RefusalReason::NotAuthority),
        JoinRefusal::Archived | JoinRefusal::Ended => None,
    }
}

/// The refusal the closed sets can name for a join the record voids; `None` for a reason they
/// cannot (a member already, a key that is not the invited one, a used invite, a fork).
fn void_refusal(reason: VoidReason) -> Option<JoinRefusal> {
    match reason {
        VoidReason::TermsChanged(_) => Some(JoinRefusal::TermsChanged),
        VoidReason::RoomFull => Some(JoinRefusal::RoomFull),
        VoidReason::TooManyMemberships => Some(JoinRefusal::TooManyMemberships),
        VoidReason::NotAuthority | VoidReason::CoopWithdrawn | VoidReason::Succeeded => {
            Some(JoinRefusal::NotAuthority)
        }
        VoidReason::Archived => Some(JoinRefusal::Archived),
        _ => None,
    }
}

/// Settle a sent row to `state`, noting when a state that ends the invite was reached.
fn settle_row(held: &mut StoredSent, state: SentState, wall: u64) {
    held.state = state;
    if !matches!(
        state,
        SentState::Sending | SentState::Offered | SentState::Joined { .. }
    ) {
        held.at_ms = Some(wall);
    }
}

fn refused_state(reason: JoinRefusal) -> SentState {
    match reason {
        JoinRefusal::Expired => SentState::Expired,
        other => SentState::Refused(other.into()),
    }
}

impl RoomHost {
    /// Drop the open copy of `room`: the next read opens it again from the files.
    fn forget_room(&self, room: &RoomId) {
        self.stores.lock().remove(room);
    }

    /// Run `change` on the one open copy of `room` this host keeps, under its lock, so two
    /// changes to one room never interleave. A copy another owner outdated is read again from
    /// the signed files, once.
    pub(super) fn with_room_mut<T>(
        &self,
        room: &RoomId,
        mut change: impl FnMut(&mut RoomStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = match stores.entry(*room) {
                std::collections::hash_map::Entry::Occupied(mut held) => {
                    if !held.get().is_current()? {
                        let mut fresh = self.open_store(room)?;
                        fresh.inherit_approval_clocks(held.get_mut());
                        *held.get_mut() = fresh;
                    }
                    held.into_mut()
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(self.open_store(room)?)
                }
            };
            let held = store.set().len();
            let outcome = change(store);
            if store.set().len() != held {
                self.room_changed(room);
                // What this entry made true of the room is written as a stop where it is due,
                // then told to the operator once.
                self.stops_after(store);
            }
            match outcome {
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
            staging: Mutex::new(HashMap::new()),
            // The first review after a start finds what the last run left.
            active: AtomicBool::new(true),
            writes: AtomicU64::new(0),
            runs: Arc::new(Mutex::new(HashSet::new())),
            landings: Arc::new(Mutex::new(HashSet::new())),
            wake: Arc::new(Notify::new()),
            interest: Mutex::new(Interest::default()),
            pending: Mutex::new(Touched::default()),
            tasks: TaskTracker::new(),
        })
    }

    fn me(&self) -> &PeerId {
        &self.signer.identity().peer_id
    }

    /// Work appeared: the next review looks, and the loop wakes.
    fn work(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        self.wake.notify_one();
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
    /// Rooms are off, this host is not the room's creator (or, in a room that has them, a
    /// co-operator) or no current member, the room is archived or ended, the target is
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
        self.work();
        self.host.invites_changed();
        match self.attempt(Job::Invite(made)).await {
            Some(Attempt::RoomsOff) => Err(RoomRefusal::PeerRoomsOff),
            Some(Attempt::OlderRustain) => Err(RoomRefusal::PeerOlderRustain),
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
        let judged: Judged<(EntryHash, u16, StoredTerms)> =
            self.host.with_room_mut(room, |store| {
                let projection = store.projection();
                if projection.current_member(&me).is_none() {
                    return Ok(Err(RoomRefusal::NotCurrentMember));
                }
                match projection.phase() {
                    Phase::Active => {}
                    Phase::Archived { .. } => return Ok(Err(RoomRefusal::RoomArchived)),
                    Phase::Ended => return Ok(Err(RoomRefusal::RoomEnded)),
                }
                if !projection.may_invite_or_remove(&me) {
                    // A room that has co-operators says so; the others keep their words.
                    return Ok(Err(if store.profile().has(Kind::CoopAppoint) {
                        RoomRefusal::NotCreatorOrCoop
                    } else {
                        RoomRefusal::NotCreator
                    }));
                }
                if projection.current_member(to).is_some() {
                    return Ok(Err(RoomRefusal::AlreadyMember));
                }
                // The fold's own count: a member that left on a fork branch holds its place until the
                // creator removes it, for the offer as for the join.
                // A member whose `leave` this copy holds on its own chain is not counted: the
                // invite entry cites that leave, and the join it makes is valid.
                let left = projection
                    .members()
                    .iter()
                    .filter(|member| {
                        member.holds_place
                            && match (member.state, member.joined) {
                                (MemberState::Left { entry }, Some(join)) => store
                                    .feed(&FeedKey::member(member.peer.clone(), &join))
                                    .any(|held| held.hash() == entry),
                                _ => false,
                            }
                    })
                    .count();
                // A room has a fixed number of memberships over its life, the ones that ended
                // included: the join would be void, so nothing is signed.
                if projection.members().len() >= store.profile().max_memberships() {
                    return Ok(Err(RoomRefusal::RoomLifetimeFull));
                }
                if projection.places_held().saturating_sub(left) >= store.profile().max_members() {
                    return Ok(Err(RoomRefusal::RoomFull));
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
                let (terms, _) = projection.terms();
                let issued_on = StoredTerms {
                    name: terms.name.clone(),
                    topic: terms.topic.clone(),
                    budget: terms.budget,
                };
                Ok(Ok((entry.hash(), projection.version(), issued_on)))
            });
        let (hash, version, issued_on) = judged.map_err(store_refusal)??;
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
                    at_ms: None,
                    terms: Some(issued_on),
                    changed: ChangedTerms::default(),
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
    ) -> Result<Option<Reply>, LinkRefusal> {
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
        // The record is read before the book: a join in it is the answer to everything, whatever
        // the row says of a clock or a terms change that came after.
        let recorded = match sent.state {
            SentState::Joined { join } => Some(join),
            _ => self.recorded_join(room, invite),
        };
        let bytes = match answer {
            Answer::Decline(reason) => {
                if let Some(join) = recorded {
                    // A no to an invite whose join is in the record: the proof goes again, so
                    // that the invitee can answer it with its own `leave`.
                    self.book
                        .change_sent(invite, |held| held.state = SentState::Joined { join })
                        .map_err(|error| link_refusal(&error))?;
                    return Ok(Some(Reply::Proof { join, fresh: None }));
                }
                if sent.state.is_open() {
                    let wall = self.wall_ms();
                    self.book
                        .change_sent_open(invite, |held| {
                            settle_row(held, SentState::Declined((*reason).into()), wall);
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
        let decided = if let Some(join) = recorded {
            self.recover(room, invite, &join, &acceptance)?
        } else {
            match sent.state {
                SentState::Declined(_) | SentState::RoomsOff | SentState::NewerRustain => {
                    return Err(LinkRefusal::NotAuthorized);
                }
                SentState::Voided(reason) => Decided::Refused(match reason {
                    InviteVoid::TermsChanged => JoinRefusal::TermsChanged,
                    InviteVoid::Archived => JoinRefusal::Archived,
                    InviteVoid::Ended => JoinRefusal::Ended,
                }),
                SentState::Refused(reason) => Decided::Refused(reason.into()),
                SentState::Expired => Decided::Refused(JoinRefusal::Expired),
                SentState::Joined { .. } => return Err(LinkRefusal::NotAuthorized),
                SentState::Sending | SentState::Offered => {
                    self.judge(room, invite, &sent, &acceptance, received)?
                }
            }
        };
        match decided {
            Decided::Mismatch | Decided::Barred => Err(LinkRefusal::NotAuthorized),
            Decided::Refused(reason) => {
                let wall = self.wall_ms();
                self.book
                    .change_sent(invite, |held| settle_row(held, refused_state(reason), wall))
                    .map_err(|error| link_refusal(&error))?;
                self.host.invites_changed();
                Ok(Some(Reply::Refused(reason)))
            }
            Decided::Joined { join, fresh } => {
                self.book
                    .change_sent(invite, |held| held.state = SentState::Joined { join })
                    .map_err(|error| link_refusal(&error))?;
                self.watch_authored(room);
                self.host.invites_changed();
                Ok(Some(Reply::Proof {
                    join,
                    fresh: fresh.then_some(join),
                }))
            }
        }
    }

    /// The join the record holds for `invite`, if it holds one.
    fn recorded_join(&self, room: &RoomId, invite: &EntryHash) -> Option<EntryHash> {
        self.host
            .read_room(room, |store| {
                store
                    .projected()
                    .invites()
                    .iter()
                    .find(|held| held.entry == *invite)
                    .and_then(|held| match held.state {
                        InviteState::Joined { join } => Some(join),
                        _ => None,
                    })
            })
            .ok()
            .flatten()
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
                return Ok(Decided::Barred);
            };
            match held.state {
                InviteState::Joined { join } => {
                    return Ok(
                        recovered(store, invite, &join, acceptance).unwrap_or(Decided::Mismatch)
                    );
                }
                InviteState::Expired { .. } => return Ok(Decided::Refused(JoinRefusal::Expired)),
                InviteState::Void(found) => {
                    return Ok(match void_refusal(found.reason) {
                        Some(reason) => Decided::Refused(reason),
                        None => Decided::Barred,
                    });
                }
                InviteState::Open => {}
            }
            if expired {
                return self.refuse(store, invite, JoinRefusal::Expired, wall);
            }
            // The record's role of this host is read now, not when the invite was issued: a
            // co-operator withdrawn since cannot confirm its own invite.
            match projection.phase() {
                Phase::Active => {}
                Phase::Archived { .. } => {
                    return self.refuse(store, invite, JoinRefusal::Archived, wall);
                }
                Phase::Ended => return self.refuse(store, invite, JoinRefusal::Ended, wall),
            }
            if projection.current_member(&me).is_none() || !projection.may_invite_or_remove(&me) {
                return self.refuse(store, invite, JoinRefusal::NotAuthority, wall);
            }
            if acceptance.terms_digest != projection.terms().0.digest() {
                return self.refuse(store, invite, JoinRefusal::TermsChanged, wall);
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
                    Ok(Decided::Joined { join, fresh: true })
                }
                Err(StoreError::Refused(reason)) => match void_refusal(reason) {
                    Some(named) => self.refuse(store, invite, named, wall),
                    None => Ok(Decided::Barred),
                },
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
            self.work();
            self.host.invites_changed();
            self.kick(Job::Answer(invite));
        }
        Ok(state)
    }

    /// Choose, on the card of `invite`, whether the room it opens gets this host's approval
    /// fallback once the join is confirmed. The choice is kept with the card and read once, at
    /// the confirmation; an answer already given keeps what it had. Nothing is written to any
    /// room here.
    ///
    /// # Errors
    ///
    /// Rooms are off, the invite is unknown or no longer open, or the book cannot be written.
    pub async fn choose_fallback(
        self: &Arc<Self>,
        invite: &EntryHash,
        on: bool,
    ) -> Result<(), RoomRefusal> {
        let invite = *invite;
        self.blocking(move |this| this.choose_fallback_blocking(&invite, on))
            .await
            .ok_or(RoomRefusal::Internal)?
    }

    fn choose_fallback_blocking(&self, invite: &EntryHash, on: bool) -> Result<(), RoomRefusal> {
        if !self.host.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let changed = self
            .book
            .change_received_open(invite, |held| held.fallback = on)
            .map_err(|error| book_refusal(&error))?;
        if !changed {
            return Err(RoomRefusal::InviteNotOpen);
        }
        self.host.invites_changed();
        Ok(())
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
        if stored.newer.is_some() {
            // Nothing of it was decoded, so nothing can be signed; an upgrade does not change
            // that: a new invite is needed.
            return Err(RoomRefusal::NewerRustain);
        }
        match stored.state {
            ReceivedState::Waiting | ReceivedState::Joined => return Ok(stored.state),
            ReceivedState::Open => {}
            _ => return Err(RoomRefusal::InviteNotOpen),
        }
        let now = self.mono.reading();
        // Another boot's reading cannot say the card ran out: accepting starts its 24 hours anew.
        if stored.expires.is_some_and(|limit| limit.passed(&now)) {
            // The card ran out of time here: it ends now, and says so.
            self.book
                .change_received_open(invite, |held| {
                    held.state = ReceivedState::Refused(InviteRefusal::Expired);
                })
                .map_err(|error| book_refusal(&error))?;
            self.host.invites_changed();
            return Err(RoomRefusal::InviteNotOpen);
        }
        check_session(session).map_err(|_| RoomRefusal::NoSession)?;
        // A session that shows the copy of a room this host left may answer an invite: of that
        // room, which the new membership takes over, or of another, which releases the session
        // from the kept copy when the join lands.
        let kept_copy = match bound_room(self.host.data_dir(), session) {
            Ok(Some(kept)) if self.is_former_member(&kept) => Some(kept),
            _ => None,
        };
        let entry = unb64(&stored.invite)
            .and_then(|bytes| verify_entry(&bytes).ok())
            .ok_or(RoomRefusal::Internal)?;
        let body =
            InviteBody::from_value(&entry.entry().body).map_err(|_| RoomRefusal::Internal)?;
        let labels = self.host.config.load().rooms.clone();
        let operator = super::local::operator_label(&labels).ok_or(RoomRefusal::NoOperatorLabel)?;
        let descriptor = MemberDescriptor {
            agent_name: labels.agent,
            domain: labels.domain,
            operator_label: operator,
            home_relay: None,
            own_limit,
            supported_versions: Profile::SUPPORTED.to_vec(),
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
        let expires = Deadline::after(&now);
        self.book
            .update(|file| {
                let taken = match scan(&rooms, &session_owned)? {
                    Some(kept) => kept_copy != Some(kept),
                    None => false,
                };
                if taken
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
                        held.expires = expires;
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

    /// Whether this host keeps a copy of `room` in which it is no current member.
    fn is_former_member(&self, room: &RoomId) -> bool {
        let me = self.me();
        self.host
            .read_room(room, |store| store.projected().current_member(me).is_none())
            .unwrap_or(false)
    }

    /// Take back an accepted answer that still waits. The card ends as withdrawn and the
    /// session is free at once; the inviter is told with the ordinary decline if it can be
    /// reached. A join it confirms anyway is not entered: this host answers it with its own
    /// signed `leave`.
    ///
    /// # Errors
    ///
    /// Rooms are off, the invite is unknown or is not an answer that waits, or the files
    /// cannot be written.
    pub async fn withdraw(self: &Arc<Self>, invite: &EntryHash) -> Result<(), RoomRefusal> {
        let invite = *invite;
        self.blocking(move |this| this.withdraw_blocking(&invite))
            .await
            .ok_or(RoomRefusal::Internal)??;
        self.staging.lock().remove(&invite);
        // The answer that was taken is not asked again at its slow pace: the decline goes now.
        self.schedule.lock().remove(&Job::Answer(invite));
        self.work();
        self.host.invites_changed();
        self.kick(Job::Answer(invite));
        Ok(())
    }

    fn withdraw_blocking(&self, invite: &EntryHash) -> Result<(), RoomRefusal> {
        if !self.host.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        self.book
            .update(|file| {
                let Some(held) = file.received_mut(invite) else {
                    return Ok((Err(RoomRefusal::UnknownInvite), false));
                };
                match held.state {
                    ReceivedState::Waiting => {
                        held.state = ReceivedState::Withdrawn;
                        // The acceptance stays: a join that comes later is checked against it.
                        held.answered = false;
                        Ok((Ok(()), true))
                    }
                    ReceivedState::Withdrawn => Ok((Ok(()), false)),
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
        self.work();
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
                    // An invite that was never decoded has no hash the inviter knows: the
                    // card ends here and nothing is sent. The inviter was told at the wire.
                    ReceivedState::Open if held.newer.is_some() => {
                        held.state = ReceivedState::Declined;
                        Ok((Ok(()), true))
                    }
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
            RoomOp::InviteVoid {
                invite,
                reason,
                changed,
            } if invite == named => self.on_void(from, room, invite, reason, changed).await,
            RoomOp::Answer { invite, answer } if invite == named => {
                self.on_answer(from, room, version, invite, answer).await
            }
            RoomOp::JoinResult { invite, outcome } if invite == named => {
                self.on_result(from, room, invite, outcome).await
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
            self.work();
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
            || signed.author != *from
        {
            return Err(LinkRefusal::Malformed);
        }
        // The creator signs the invite of a room of a profile with one authority holder. A room
        // with co-operators has invites of theirs too; whether the signer held the authority is
        // not for the invitee to judge: it reads nothing of the record before a valid join, and
        // the join it gets carries the proof of the role, judged then.
        if !inviter_may_sign(version, &signed.author, &genesis.entry().author) {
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
        let now = self.mono.reading();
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
            inviter: inviter_of(&creation.creator, &genesis, from, invite),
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
            // This host's own clock, from the receipt on: the card does not outlive the
            // inviter's 24 hours by more than the time it took to arrive.
            expires: Deadline::after(&now),
            leave: None,
            leave_sent: false,
            fallback: false,
            newer: None,
            changed: ChangedTerms::default(),
        };
        self.book
            .update(|file| {
                if file.received.iter().any(|held| held.hash == stored.hash) {
                    return Ok(((), false));
                }
                file.add_received(stored, &now).map(|()| ((), true))
            })
            .map_err(|error| link_refusal(&error))
    }

    /// Keep a card for an invite to a room of a version this build cannot serve. It was refused
    /// at the wire, so only what the envelope showed is known: who sent it, the room and the
    /// version. Only a promoted pairing's invite is kept, with rooms on, within the book's
    /// bounds and with its expiry; one card stands for one inviter, room and version.
    pub async fn keep_newer(self: &Arc<Self>, from: PeerId, room: RoomId, version: u32) {
        let kept = self
            .blocking(move |this| this.keep_newer_blocking(&from, &room, version))
            .await
            .unwrap_or(false);
        if kept {
            self.work();
            self.host.invites_changed();
        }
    }

    fn keep_newer_blocking(&self, from: &PeerId, room: &RoomId, version: u32) -> bool {
        if !self.host.rooms_enabled() || self.pairings.paired(from).is_none() {
            return false;
        }
        let mut id = Vec::new();
        id.extend_from_slice(b"rustain.room.newer.");
        id.extend_from_slice(from.as_str().as_bytes());
        id.extend_from_slice(room.as_hash().as_bytes());
        id.extend_from_slice(&version.to_be_bytes());
        let now = self.mono.reading();
        let stored = StoredReceived {
            hash: EntryHash::from_hash(Hash32::of(&id)),
            from: from.clone(),
            room: *room,
            version: u16::try_from(version).unwrap_or(u16::MAX),
            genesis: String::new(),
            invite: String::new(),
            terms: StoredTerms {
                name: String::new(),
                topic: String::new(),
                budget: Budget {
                    tokens: None,
                    cost_micros: None,
                },
            },
            inviter: MemberDescriptor {
                agent_name: String::new(),
                domain: String::new(),
                operator_label: String::new(),
                home_relay: None,
                own_limit: Budget {
                    tokens: None,
                    cost_micros: None,
                },
                supported_versions: Vec::new(),
            },
            roster: Vec::new(),
            received_at_ms: self.wall_ms(),
            state: ReceivedState::Open,
            session: None,
            answer: None,
            answered: false,
            expires: Deadline::after(&now),
            leave: None,
            leave_sent: false,
            fallback: false,
            newer: Some(version),
            changed: ChangedTerms::default(),
        };
        self.book
            .update(|file| {
                if file.received.iter().any(|held| held.hash == stored.hash) {
                    return Ok((false, false));
                }
                file.add_received(stored, &now).map(|()| (true, true))
            })
            .unwrap_or(false)
    }

    async fn on_void(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        invite: EntryHash,
        reason: wire::VoidReason,
        changed: ChangedTerms,
    ) -> RoomReply {
        let reply = self
            .blocking(move |this| this.receive_void(&from, &room, &invite, reason.into(), changed))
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
        named: ChangedTerms,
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
                held.changed = named;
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
        // A proof of this invite is going out: the answer is taken and starts nothing, and costs
        // this one lookup.
        if self.runs.lock().contains(&invite) {
            return RoomReply::Accepted;
        }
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
            Ok(Some(Reply::Refused(reason))) => {
                let this = Arc::clone(self);
                self.spawn(async move {
                    let outcome = JoinOutcome::Refused(reason);
                    let sent = this
                        .send(&room, version, &to, RoomOp::JoinResult { invite, outcome })
                        .await;
                    if !matches!(sent, Ok(RoomReply::Accepted)) {
                        tracing::debug!("shared room: a join result was not delivered");
                    }
                });
                RoomReply::Accepted
            }
            Ok(Some(Reply::Proof { join, fresh })) => {
                let Some(run) = Run::claim(&self.runs, invite) else {
                    return RoomReply::Accepted;
                };
                let this = Arc::clone(self);
                self.spawn(async move {
                    let _run = run;
                    this.send_proof(room, version, &to, invite, join).await;
                    if let Some(join) = fresh {
                        this.announce(room, invite, join, to).await;
                    }
                });
                RoomReply::Accepted
            }
        }
    }

    /// Send the proof of `join` one page after the other, each read when the one before it was
    /// taken. A page the invitee did not take ends the run, and its next ask starts it again.
    async fn send_proof(
        self: &Arc<Self>,
        room: RoomId,
        version: u16,
        to: &PeerId,
        invite: EntryHash,
        join: EntryHash,
    ) {
        let plan = self
            .blocking(move |this| {
                this.host
                    .read_room(&room, |store| proof_plan(store, &join))
                    .ok()
                    .flatten()
            })
            .await
            .flatten()
            .map(Arc::new);
        let Some(plan) = plan else {
            return;
        };
        let mut at = 0;
        loop {
            let held = Arc::clone(&plan);
            let page = self
                .blocking(move |this| {
                    this.host
                        .read_room(&room, |store| proof_page(store, &join, &held, at))
                        .ok()
                        .flatten()
                })
                .await
                .flatten();
            let Some((outcome, next)) = page else {
                return;
            };
            let sent = self
                .send(&room, version, to, RoomOp::JoinResult { invite, outcome })
                .await;
            if !matches!(sent, Ok(RoomReply::Accepted)) {
                tracing::debug!("shared room: a join result was not delivered");
                return;
            }
            if next >= plan.len() {
                return;
            }
            at = next;
        }
    }

    async fn on_result(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        invite: EntryHash,
        outcome: JoinOutcome,
    ) -> RoomReply {
        let landed = self
            .blocking(move |this| this.receive_result(&from, &room, &invite, outcome))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match landed {
            Err(refusal) => RoomReply::Refused(refusal),
            Ok(Landing::Staged) => RoomReply::Accepted,
            Ok(Landing::Leaving) => {
                self.work();
                self.host.invites_changed();
                self.kick(Job::Leave(invite));
                RoomReply::Accepted
            }
            Ok(Landing::Settled | Landing::Landed) => {
                self.host.invites_changed();
                RoomReply::Accepted
            }
        }
    }

    /// Take one frame of the inviter's result for an invite this host accepted.
    fn receive_result(
        &self,
        from: &PeerId,
        room: &RoomId,
        invite: &EntryHash,
        outcome: JoinOutcome,
    ) -> Result<Landing, LinkRefusal> {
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
                        .change_received_open(invite, |held| {
                            held.state = ReceivedState::Refused(reason.into());
                        })
                        .map_err(|error| link_refusal(&error))?;
                    self.staging.lock().remove(invite);
                }
                Ok(Landing::Settled)
            }
            JoinOutcome::Joined { join, closure } => {
                match stored.state {
                    ReceivedState::Joined => return Ok(Landing::Settled),
                    ReceivedState::Waiting => {}
                    // The answer was taken back or ran out, and the inviter joined this host
                    // all the same: it does not enter the room, it leaves.
                    ReceivedState::Withdrawn | ReceivedState::Refused(InviteRefusal::Expired)
                        if matches!(stored.answer, Some(StoredAnswer::Accept(_))) =>
                    {
                        self.staging.lock().remove(invite);
                        return self.leave_unentered(&stored, &join);
                    }
                    _ => return Err(LinkRefusal::NotAuthorized),
                }
                // A landing that outlasts the inviter's wait is asked again by the same frame:
                // the repeat says that one is under way and starts none.
                let Some(_landing) = Run::claim(&self.landings, *invite) else {
                    return Err(LinkRefusal::Busy);
                };
                let Some(stage) = self.stage(&stored, &join, &closure)? else {
                    return Ok(Landing::Staged);
                };
                self.land(&stored, stage)?;
                Ok(Landing::Landed)
            }
        }
    }

    /// Sign this host's `leave` for the membership `join` opens, which this host never
    /// entered, and keep it until the inviter has taken it. The join is checked to be the one
    /// this host's own acceptance made.
    fn leave_unentered(
        &self,
        stored: &StoredReceived,
        join: &ObjectBytes,
    ) -> Result<Landing, LinkRefusal> {
        if stored.leave.is_some() {
            return Ok(Landing::Settled);
        }
        let invalid = |_| LinkRefusal::Malformed;
        let join = verify_entry(join.as_bytes()).map_err(invalid)?;
        let Some(StoredAnswer::Accept(statement)) = &stored.answer else {
            return Err(LinkRefusal::NotAuthorized);
        };
        let accepted = unb64(statement)
            .ok_or(LinkRefusal::NotAuthorized)
            .and_then(|bytes| read_acceptance(&bytes, stored.version).map_err(invalid))?;
        let wrapped = JoinBody::from_value(&join.entry().body, stored.version).map_err(invalid)?;
        if join.entry().kind != Kind::Join
            || join.room_id() != stored.room
            || join.entry().author != stored.from
            || wrapped.acceptance != accepted
        {
            return Err(LinkRefusal::Malformed);
        }
        let signed = sign_entry(
            &self.signer,
            UnsignedEntry {
                v: stored.version,
                room: Some(stored.room),
                author: self.me().clone(),
                membership: Some(*join.hash().as_hash()),
                seq: 0,
                prev: None,
                deps: vec![join.hash()],
                actor: Actor::Operator,
                at_ms: self.wall_ms(),
                kind: Kind::Leave,
                body: json!({}),
            },
        )
        .map_err(|_| LinkRefusal::NotAuthorized)?;
        let leave = b64(signed.as_bytes());
        self.book
            .change_received(&stored.hash, |held| {
                if held.leave.is_none() {
                    held.leave = Some(leave);
                    held.leave_sent = false;
                }
            })
            .map_err(|error| link_refusal(&error))?;
        Ok(Landing::Leaving)
    }

    /// Keep one page of a join's proof. The proof is handed back, taken out of the staging
    /// area, once every cause of everything staged is staged.
    fn stage(
        &self,
        stored: &StoredReceived,
        join: &ObjectBytes,
        closure: &[ObjectBytes],
    ) -> Result<Option<Stage>, LinkRefusal> {
        let invalid = |_| LinkRefusal::Malformed;
        let join = verify_entry(join.as_bytes()).map_err(invalid)?;
        if join.entry().kind != Kind::Join
            || join.room_id() != stored.room
            || join.entry().author != stored.from
        {
            return Err(LinkRefusal::Malformed);
        }
        let genesis = unb64(&stored.genesis)
            .and_then(|bytes| verify_entry(&bytes).ok())
            .ok_or(LinkRefusal::NotAuthorized)?;
        let mut proof = Vec::with_capacity(closure.len());
        for held in closure {
            let entry = verify_entry(held.as_bytes()).map_err(invalid)?;
            if entry.room_id() != stored.room {
                return Err(LinkRefusal::Malformed);
            }
            proof.push(entry);
        }
        let mut staging = self.staging.lock();
        // A run for another join entry of the same invite starts the proof over.
        let fresh = staging
            .get(&stored.hash)
            .is_none_or(|held| held.join.hash() != join.hash());
        if fresh {
            staging.insert(stored.hash, Stage::new(join, genesis.hash()));
        }
        let Some(stage) = staging.get_mut(&stored.hash) else {
            return Err(LinkRefusal::NotAuthorized);
        };
        for entry in proof {
            stage.add(entry);
        }
        if stage.over() {
            staging.remove(&stored.hash);
            return Err(LinkRefusal::TooLarge);
        }
        if stage.whole() {
            return Ok(staging.remove(&stored.hash));
        }
        Ok(None)
    }

    /// Verify a whole proof on a scratch set, then make the room: created from the genesis,
    /// bound to the accepting session, filled with the proof and the join in causal order.
    /// Nothing is written before the join verifies.
    fn land(&self, stored: &StoredReceived, stage: Stage) -> Result<(), LinkRefusal> {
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
        let Stage { join, entries, .. } = stage;
        let wrapped = JoinBody::from_value(&join.entry().body, stored.version).map_err(invalid)?;
        if wrapped.acceptance != accepted {
            return Err(LinkRefusal::Malformed);
        }
        let me = self.me();
        let mut scratch = VerifiedSet::new(&genesis).map_err(|_| LinkRefusal::Malformed)?;
        for entry in entries.values().chain(std::iter::once(&join)) {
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
            // A copy of this room is kept from an earlier membership: the new membership
            // takes it over, bound to the session that accepted.
            Err(StoreError::RoomExists(held)) if held == stored.room => {
                RoomStore::rebind(self.host.data_dir(), &held, session, &stored.hash).map_err(
                    |error| {
                        tracing::warn!(%error, "shared room: the kept room could not be rebound");
                        LinkRefusal::NotAuthorized
                    },
                )?;
                self.host.forget_room(&held);
            }
            // The session still shows the kept copy of another room it left: that copy is
            // released (it stays on disk), and the room of the join takes the session.
            Err(StoreError::AlreadyBound(held)) if self.is_former_member(&held) => {
                RoomStore::release(self.host.data_dir(), &held, session).map_err(|error| {
                    tracing::warn!(%error, "shared room: the kept room could not be released");
                    LinkRefusal::NotAuthorized
                })?;
                self.host.forget_room(&held);
                RoomStore::create_joined(self.host.data_dir(), session, &genesis, &stored.hash)
                    .map_err(|error| {
                        tracing::warn!(%error, "shared room: the room of a confirmed join could not be made");
                        LinkRefusal::NotAuthorized
                    })?;
            }
            Err(error) => {
                tracing::warn!(%error, "shared room: the room of a confirmed join could not be made");
                return Err(LinkRefusal::NotAuthorized);
            }
        }
        let mut everything = entries;
        everything.insert(join.hash(), join);
        // The whole proof is stored as one batch: each feed file once, one sync per file.
        self.host
            .ingest_batch(&stored.room, &causal_order(everything))
            .map_err(|error| {
                tracing::warn!(%error, "shared room: a confirmed join could not be stored");
                LinkRefusal::NotAuthorized
            })?;
        if stored.fallback {
            self.host.enable_joined_fallback(&stored.room, &self.signer);
        }
        self.book
            .change_received(&stored.hash, |held| held.state = ReceivedState::Joined)
            .map_err(|error| link_refusal(&error))?;
        self.watch_card(&stored.room);
        Ok(())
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
        // The deadline is met by this attempt; the next one is set when it ends.
        slot.next = None;
        true
    }

    fn finish(&self, job: Job, attempt: Attempt) {
        let now = self.clock.now();
        let mut schedule = self.schedule.lock();
        match attempt {
            Attempt::Done | Attempt::RoomsOff | Attempt::OlderRustain => {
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
                // A duty that waits on its backoff is not looked at until it is due: the loop
                // sleeps to that time.
                if matches!(job, Job::Hand(_)) {
                    self.wake.notify_one();
                }
            }
        }
    }

    /// How long until the earliest hand-over that waits on its backoff is due; `None` when
    /// none does.
    fn next_retry(&self) -> Option<Duration> {
        let now = self.clock.now();
        self.schedule
            .lock()
            .iter()
            .filter(|(job, _)| matches!(job, Job::Hand(_)))
            .filter_map(|(_, slot)| slot.next)
            .map(|next| next.saturating_duration_since(now))
            .min()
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
            Job::Leave(hash) => self.deliver_leave(&hash).await,
            Job::Hand(hash) => self.deliver_hand(&hash).await,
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
            // Final for this invite: the invitee's rustain is too old for the room, and no
            // retry changes that.
            Ok(RoomReply::Refused(LinkRefusal::UnsupportedVersion)) => SentState::NewerRustain,
            _ => return Attempt::Failed,
        };
        let changed = self
            .blocking(move |this| {
                let wall = this.wall_ms();
                this.book
                    .change_sent(&hash, |held| {
                        if held.state == SentState::Sending {
                            settle_row(held, state, wall);
                        }
                    })
                    .is_ok()
            })
            .await;
        self.host.invites_changed();
        match (changed, state) {
            (Some(true), SentState::RoomsOff) => Attempt::RoomsOff,
            (Some(true), SentState::NewerRustain) => Attempt::OlderRustain,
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
            changed: sent.changed,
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
            // A withdrawn acceptance, or one that ran out of time, is told as the ordinary decline.
            (
                ReceivedState::Withdrawn | ReceivedState::Refused(InviteRefusal::Expired),
                Some(StoredAnswer::Accept(_)),
            ) if !stored.answered => (Answer::Decline(DeclineReason::Declined), false),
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

    async fn deliver_leave(self: &Arc<Self>, hash: &EntryHash) -> Attempt {
        let hash = *hash;
        let Some(Some(stored)) = self
            .blocking(move |this| this.book.received_one(&hash).ok().flatten())
            .await
        else {
            return Attempt::Failed;
        };
        let Some(entry) = stored
            .leave
            .as_deref()
            .filter(|_| !stored.leave_sent)
            .and_then(unb64)
            .and_then(|bytes| ObjectBytes::entry(bytes).ok())
        else {
            return Attempt::Done;
        };
        let op = RoomOp::Push {
            entries: vec![entry],
        };
        match self
            .send(&stored.room, stored.version, &stored.from, op)
            .await
        {
            Ok(RoomReply::Accepted) => {
                self.blocking(move |this| {
                    this.book
                        .change_received(&hash, |held| held.leave_sent = true)
                        .ok()
                })
                .await;
                Attempt::Done
            }
            _ => Attempt::Failed,
        }
    }

    /// Push the invitee of a join the record voided the entry that voided it and what it rests
    /// on, the way a removal is handed to the member it removes. The duty ends when the invitee
    /// took every page, or when the record stopped voiding the join. Anything else is tried
    /// again on the backoff: a refusal says the invitee's copy does not count this host a
    /// member, which is also what an invitee that has not landed yet answers, and a pairing that
    /// is gone may come back; neither tells that the evidence was received.
    async fn deliver_hand(self: &Arc<Self>, join: &EntryHash) -> Attempt {
        let join = *join;
        let prepared = self
            .blocking(move |this| {
                let hand = this
                    .book
                    .read()
                    .ok()?
                    .hands
                    .into_iter()
                    .find(|held| held.join == join)?;
                if hand.state != VoidHand::Owed {
                    return Some(None);
                }
                // What is owed is judged first, from one read of the record: the invalidator and
                // its pages are one thing, and a duty the record no longer owes goes whether or
                // not its invitee can be reached.
                let sent = this
                    .host
                    .read_room(&hand.room, |store| void_pushes(store, &join))
                    .ok()?;
                let Some((sent_by, pushes)) = sent else {
                    let row = hand.by;
                    this.book
                        .update(|file| {
                            file.hands
                                .retain(|held| !(held.join == join && held.by == row));
                            Ok(((), true))
                        })
                        .ok()?;
                    this.work();
                    return Some(None);
                };
                // A pairing that is not there now reaches nobody: the duty waits for it.
                this.pairings.paired(&hand.to)?;
                Some(Some((hand, sent_by, pushes)))
            })
            .await
            .flatten();
        let (hand, sent_by, pushes) = match prepared {
            None => return Attempt::Failed,
            Some(None) => return Attempt::Done,
            Some(Some(found)) => found,
        };
        for entries in pushes {
            let request = RoomRequest {
                version: hand.version,
                room: hand.room,
                to: hand.to.clone(),
                op: RoomOp::Push { entries },
            };
            let route = match self.link.route_handover(&request).await {
                Ok(route) => route,
                Err(_) => return Attempt::Failed,
            };
            match self.link.send_handover(&route, request).await {
                Ok(RoomReply::Accepted) => {}
                _ => return Attempt::Failed,
            }
        }
        // Taken is what was sent: the row says so only where it still names the invalidator
        // whose pages went out; a row that names another is owed again and is tried again.
        let taken = self
            .blocking(move |this| {
                this.book
                    .update(|file| {
                        Ok(match file.hands.iter_mut().find(|held| held.join == join) {
                            Some(held) if held.by == sent_by => {
                                held.state = VoidHand::Taken;
                                (true, true)
                            }
                            _ => (false, false),
                        })
                    })
                    .unwrap_or(false)
            })
            .await;
        self.host.invites_changed();
        // A slot that can be forgotten now may let a room that found the table full in.
        self.work();
        if taken == Some(true) {
            Attempt::Done
        } else {
            Attempt::Failed
        }
    }

    /// Whether the record voids the join of a card this host holds as `Joined`: the refusal
    /// that names why, for a join the invitee's own copy now finds void.
    fn voided_join_of(&self, held: &StoredReceived) -> Option<InviteRefusal> {
        let me = self.me();
        self.host
            .read_room(&held.room, |store| {
                let projection = store.projected();
                // The common case: the invite's join stands.
                let invite = projection
                    .invites()
                    .iter()
                    .find(|invite| invite.entry == held.hash)?;
                if matches!(invite.state, InviteState::Joined { .. }) {
                    return None;
                }
                store.set().iter().find_map(|entry| {
                    if entry.entry().kind != Kind::Join {
                        return None;
                    }
                    let body = JoinBody::from_verified(&entry.entry().body).ok()?;
                    if body.acceptance.invite != held.hash
                        || projection
                            .current_member(me)
                            .is_some_and(|member| member.joined == Some(entry.hash()))
                    {
                        return None;
                    }
                    match projection.status(&entry.hash())? {
                        EntryStatus::Void(found) => {
                            void_refusal(found.reason).map(InviteRefusal::from)
                        }
                        EntryStatus::Valid => None,
                    }
                })
            })
            .ok()
            .flatten()
    }

    /// Fold the rooms changed since the last look into the ones to look at again: the rooms in
    /// which this host wrote a join or holds a joined card, and every room after a start or a
    /// switch. `true` when there is one. A change of any other room costs this one lookup.
    fn gather(&self) -> bool {
        let fresh = self.host.take_touched();
        let interest = self.interest.lock();
        let mut pending = self.pending.lock();
        pending.all |= fresh.all;
        pending.rooms.extend(
            fresh
                .rooms
                .into_iter()
                .filter(|room| interest.authored.contains(room) || interest.cards.contains(room)),
        );
        pending.all || !pending.rooms.is_empty()
    }

    /// Sign `refused(room_full)` for each of `joins`, the joins this host wrote and the room's
    /// capacity voided, once: a join already said so for is skipped, so a restart or a second
    /// review writes nothing. `true` when an entry was written.
    fn say_capacity_lost(&self, room: &RoomId, joins: &[EntryHash]) -> bool {
        let wall = self.wall_ms();
        let written = self.host.with_room_mut(room, |store| {
            let mut wrote = false;
            for join in joins {
                // Verdicts move as entries arrive, and `joins` was read before this lock: say it
                // only of a join that is still lost to capacity.
                if !unrefused_loss(store, join) {
                    continue;
                }
                match self.record_refusal(store, join, RefusalReason::RoomFull, wall) {
                    Ok(()) => wrote = true,
                    // This host's copy no longer lets it write (it was removed): the join is
                    // found void by the record all the same, and nothing more can be said.
                    Err(StoreError::Stale) => return Err(StoreError::Stale),
                    Err(error) => {
                        tracing::debug!(%error, "shared room: capacity refusal not written")
                    }
                }
            }
            Ok(wrote)
        });
        written.unwrap_or(false)
    }

    /// A join this host wrote is in `room`: its record is looked at from now on, and once now,
    /// since the room may have changed before it was registered.
    fn watch_authored(&self, room: &RoomId) {
        self.interest.lock().authored.insert(*room);
        self.host.room_changed(room);
    }

    /// A card of this host is joined in `room`: likewise.
    fn watch_card(&self, room: &RoomId) {
        self.interest.lock().cards.insert(*room);
        self.host.room_changed(room);
    }

    /// Look at the rooms [`Self::gather`] kept: write down the hand-over of every join this
    /// host wrote and the record voids, and end the card of every join of this host's own the
    /// record voids. `true` when a card ended. A room that only posts arrived in is not read
    /// beyond its own joins and not at all when this host holds none.
    fn look(&self) -> bool {
        self.gather();
        let scope = std::mem::take(&mut *self.pending.lock());
        let rooms: Vec<RoomId> = if scope.all {
            {
                // Every stored room is read once, and what makes a room interesting is found
                // again from the record and the book.
                let mut interest = self.interest.lock();
                *interest = Interest::default();
                if let Ok(book) = self.book.read() {
                    interest.cards.extend(
                        book.received
                            .iter()
                            .filter(|held| held.state == ReceivedState::Joined)
                            .map(|held| held.room),
                    );
                }
            }
            stored_rooms(&self.host)
        } else {
            scope.rooms.into_iter().collect()
        };
        let me = self.me().clone();
        let mut ended = false;
        // Rooms whose duties could not be written down: looked at again when a slot frees.
        let mut blocked: Vec<RoomId> = Vec::new();
        for room in rooms {
            let Ok(mut found) = self.host.read_room(&room, |store| seen(store, &me)) else {
                continue;
            };
            if !found.unrefused.is_empty() && self.say_capacity_lost(&room, &found.unrefused) {
                let Ok(again) = self.host.read_room(&room, |store| seen(store, &me)) else {
                    continue;
                };
                found = again;
            }
            if found.authored {
                self.interest.lock().authored.insert(room);
            }
            if !found.voided.is_empty() {
                let duties: Vec<StoredHand> = found
                    .voided
                    .into_iter()
                    .map(|voided| StoredHand {
                        join: voided.join,
                        by: voided.by,
                        invite: voided.invite,
                        room,
                        to: voided.joiner,
                        version: found.version,
                        state: VoidHand::Owed,
                    })
                    .collect();
                let written = self.book.update(|file| {
                    let mut any = false;
                    let mut full = false;
                    for duty in duties.iter().cloned() {
                        match file.owe_hand(duty) {
                            Ok(wrote) => any |= wrote,
                            Err(_) => {
                                full = true;
                                break;
                            }
                        }
                    }
                    Ok((full, any))
                });
                // Every kept duty is still owed, or the book could not be written: the room
                // stays pending until a duty is paid and a slot frees.
                if written.unwrap_or(true) {
                    blocked.push(room);
                }
            }
            // Only a host whose own copy no longer counts it a member can hold a join void.
            let held_card = self.interest.lock().cards.contains(&room);
            if held_card && !found.member {
                ended |= self.refuse_voided_cards(&room);
            }
        }
        if !blocked.is_empty() {
            self.pending.lock().rooms.extend(blocked);
        }
        ended
    }

    /// End the joined cards of `room` whose join this host's own copy now finds void: the
    /// card ends refused, and the copy is a kept one like any of a room this host is no
    /// member of.
    fn refuse_voided_cards(&self, room: &RoomId) -> bool {
        let Ok(book) = self.book.read() else {
            return false;
        };
        let mut ended = false;
        let mut remaining = false;
        for held in book
            .received
            .iter()
            .filter(|held| held.room == *room && held.state == ReceivedState::Joined)
        {
            let Some(reason) = self.voided_join_of(held) else {
                remaining = true;
                continue;
            };
            let wrote = self.book.change_received(&held.hash, |card| {
                if card.state == ReceivedState::Joined {
                    card.state = ReceivedState::Refused(reason);
                }
            });
            ended |= wrote.as_ref().is_ok_and(|wrote| *wrote);
            // A card that could not be ended keeps its room watched.
            remaining |= wrote.is_err();
        }
        if !remaining {
            self.interest.lock().cards.remove(room);
        }
        ended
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
        // Writes that land after this point leave the loop awake, whatever this book says.
        let seen = self.writes.load(Ordering::SeqCst);
        // What the record voided since the last look is written down before the book is read.
        let mut changed = self.look();
        let Ok(book) = self.book.read() else {
            return Vec::new();
        };
        let now = self.mono.reading();
        let mut jobs = Vec::new();
        let mut busy = false;
        // A duty that is owed waits on its own backoff: the loop sleeps to that time.
        jobs.extend(
            book.hands
                .iter()
                .filter(|hand| hand.state == VoidHand::Owed)
                .map(|hand| Job::Hand(hand.join)),
        );
        for sent in &book.sent {
            match sent.state {
                SentState::Sending | SentState::Offered => {
                    busy = true;
                    if let Some(join) = self.recorded_join(&sent.room, &sent.hash) {
                        // The record decides: a join in it is never an expired or voided invite.
                        changed |= self.set_sent(&sent.hash, SentState::Joined { join }, true);
                        self.watch_authored(&sent.room);
                    } else if sent.deadline.expired(&now) {
                        changed |= self.set_sent(&sent.hash, SentState::Expired, true);
                    } else if let Some(ended) = self.phase_void(sent) {
                        // The room was archived or has no member left: the invite cannot
                        // become a join, and the invitee is told which.
                        let void = SentState::Voided(ended);
                        if self.void_row(&sent.hash, void, ChangedTerms::default()) {
                            changed = true;
                            jobs.push(Job::Void(sent.hash));
                        }
                    } else if let Some(moved) = self.terms_moved(sent) {
                        let void = SentState::Voided(InviteVoid::TermsChanged);
                        if self.void_row(&sent.hash, void, moved) {
                            changed = true;
                            jobs.push(Job::Void(sent.hash));
                        }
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
            let mut owes = match (&held.state, &held.answer) {
                (ReceivedState::Waiting, Some(StoredAnswer::Accept(_))) => true,
                (ReceivedState::Declined, Some(StoredAnswer::Decline(_)))
                | (ReceivedState::Withdrawn, Some(StoredAnswer::Accept(_)))
                | (ReceivedState::Refused(InviteRefusal::Expired), Some(StoredAnswer::Accept(_))) => {
                    !held.answered
                }
                _ => false,
            };
            if held.state.is_open() && held.expires.is_some() {
                // A card with a deadline of its own is looked at until it ends: nothing else
                // wakes the loop when the time runs out or the boot changes.
                busy = true;
            }
            let timed = held
                .expires
                .is_some_and(|limit| limit.rebooted(&now) || limit.passed(&now));
            if timed && (held.state.is_open() || owes) {
                // This host's own clock ends a card that was never answered, and an answer
                // that was never confirmed; after a reboot it starts again instead.
                let hash = held.hash;
                let lapse = self
                    .book
                    .update(|file| {
                        Ok(match file.received_mut(&hash) {
                            Some(card) => (card.lapse(&now), true),
                            None => (Lapse::Held, false),
                        })
                    })
                    .unwrap_or(Lapse::Held);
                match lapse {
                    Lapse::Ended => {
                        self.staging.lock().remove(&held.hash);
                        changed = true;
                        // An answer that was waiting is told as a decline.
                        busy |= matches!(held.state, ReceivedState::Waiting);
                        continue;
                    }
                    Lapse::GaveUp => owes = false,
                    Lapse::Held => {}
                }
            }
            if owes {
                busy = true;
                jobs.push(Job::Answer(held.hash));
            }
            if held.leave.is_some() && !held.leave_sent {
                busy = true;
                jobs.push(Job::Leave(held.hash));
            }
        }
        self.active.store(false, Ordering::SeqCst);
        if busy || self.writes.load(Ordering::SeqCst) != seen {
            self.active.store(true, Ordering::SeqCst);
        }
        if changed {
            self.host.invites_changed();
        }
        jobs
    }

    /// Settle an open row to `state`, if it is still open when the change is written.
    fn set_sent(&self, hash: &EntryHash, state: SentState, notified: bool) -> bool {
        let wall = self.wall_ms();
        self.book
            .change_sent_open(hash, |held| {
                settle_row(held, state, wall);
                held.notified = notified;
            })
            .unwrap_or(false)
    }

    /// Void an open row, naming the terms that changed.
    fn void_row(&self, hash: &EntryHash, state: SentState, changed: ChangedTerms) -> bool {
        let wall = self.wall_ms();
        self.book
            .change_sent_open(hash, |held| {
                settle_row(held, state, wall);
                held.notified = false;
                held.changed = changed;
            })
            .unwrap_or(false)
    }

    /// Why `sent` can no longer become a join because of the room's phase, if it cannot. Always
    /// `None` for a room of a profile that has no archive.
    fn phase_void(&self, sent: &StoredSent) -> Option<InviteVoid> {
        self.host
            .read_room(&sent.room, |store| match store.projected().phase() {
                Phase::Active => None,
                Phase::Archived { .. } => Some(InviteVoid::Archived),
                Phase::Ended => Some(InviteVoid::Ended),
            })
            .ok()
            .flatten()
    }

    /// Which terms are no longer the ones `sent` was issued on, if any are. A change of the
    /// roster alone never moves them. A row without a snapshot of its terms names none.
    fn terms_moved(&self, sent: &StoredSent) -> Option<ChangedTerms> {
        self.host
            .read_room(&sent.room, |store| {
                let projection = store.projected();
                let moved = projection
                    .invites()
                    .iter()
                    .find(|held| held.entry == sent.hash)
                    .is_some_and(|held| held.terms_digest != projection.terms().0.digest());
                moved.then(|| {
                    let (now, _) = projection.terms();
                    sent.terms
                        .as_ref()
                        .map(|then| ChangedTerms {
                            name: then.name != now.name,
                            topic: then.topic != now.topic,
                            tokens: then.budget.tokens != now.budget.tokens,
                            money: then.budget.cost_micros != now.budget.cost_micros,
                        })
                        .unwrap_or_default()
                })
            })
            .ok()
            .flatten()
    }

    /// The daemon's loop. It holds the join half weakly and ends when the half is dropped. It
    /// sleeps until work appears; with work it looks about once a second, and with rooms off it
    /// does nothing but read the switch every ten seconds.
    pub async fn run(this: Weak<Self>) {
        let Some((wake, mut record)) = this
            .upgrade()
            .map(|join| (Arc::clone(&join.wake), join.host.watch_record()))
        else {
            return;
        };
        loop {
            let pause = match this.upgrade() {
                None => return,
                Some(join) if !join.host.rooms_enabled() => Some(OFF_LOOK),
                Some(join) if join.active.load(Ordering::SeqCst) => Some(TICK),
                // Nothing needs a look but a hand-over that waits on its backoff: sleep to it.
                Some(join) => join.next_retry(),
            };
            // A change of a room's record can void a join this host wrote or confirmed: the
            // review looks at that room then, and goes quiet again when nothing is left.
            let mut recorded = false;
            let mut timed = false;
            match pause {
                Some(pause) => {
                    tokio::select! {
                        () = tokio::time::sleep(pause) => timed = true,
                        () = wake.notified() => {}
                        changed = record.changed() => recorded = changed.is_ok(),
                    }
                }
                None => {
                    tokio::select! {
                        () = wake.notified() => {}
                        changed = record.changed() => recorded = changed.is_ok(),
                    }
                }
            }
            let Some(join) = this.upgrade() else {
                return;
            };
            // A change in a room this host has no join in wakes nothing.
            if (recorded && join.gather()) || timed {
                join.active.store(true, Ordering::SeqCst);
            }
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
        join: *join,
        fresh: false,
    })
}

#[cfg(test)]
#[path = "join_tests.rs"]
mod tests;

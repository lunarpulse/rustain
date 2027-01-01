//! Keeping every member's copy of a room whole (AD-2801 rule 4, AD-2805; Story 28.1, slice 6).
//!
//! Members exchange **head statements**: each host signs, after every durable change of its
//! copy, one statement that names the head of every feed it holds, and sends it to every other
//! current member. A member that reads a statement naming entries it lacks **pulls** them, in
//! pages, from the member that sent it; a member whose statement shows it lacks entries this
//! host holds is sent this host's statement in return, so it pulls from here. Nothing in the
//! exchange needs the creator: any member serves any entry of the room, departed authors'
//! entries included, and a room works while its inviter is away.
//!
//! # What a statement is worth
//!
//! A statement is stored under its **attester**, never under whoever forwarded it, and only for
//! the creator or a member a held join names (so for a former member too). Statements are
//! ranked by the positions they name and never by their clock (`VerifiedHeads::replaces`): an
//! old statement changes nothing, and one signed with a far-future clock is no better than its
//! positions. The record layer of a post's outcome reads them (`record_outcome`).
//!
//! # A feed that forks
//!
//! A member that signs two entries at one position makes its feed void from there on, for every
//! host that holds both. A feed whose announced head is not on this host's chain is asked with
//! a locator (see [`FeedWant`]): the hashes of entries of that feed this host holds, at the head
//! of each branch it knows and 1, 2, 4, 8, … below it down to the first, at most 16. The member
//! serves from after the highest of them that lies on its own chain, and serves asked hashes
//! before chains, so two branches of any length are bridged from their common entry, and what
//! arrives in chain order is stored (on the chain or as fork evidence), never parked. The first
//! pair that proves a fork is pushed once to every member that does not name it. A host that
//! holds the proof asks that feed for nothing while no entry waits for a cause, so the traffic
//! ends with the proof.
//!
//! # What is bounded
//!
//! - A pull is asked only of a current member and answered only to a current member, judged on
//!   fresh state per frame, with one room's entries only ([`serve_page`]).
//! - A page is accepted only as the answer to a pull this host sent that member and has not had
//!   answered: one ticket per member. An unasked page stores nothing.
//! - A page is verified whole before any of it is stored. A page that moves nothing ends the
//!   catch-up with that member: no new entry stored, none newly parked. A catch-up asks for at
//!   most [`MAX_ROUNDS`] pages, so "more" pages without end cost a bounded amount.
//! - Sends to one member are coalesced to the newest statement and retried on the [`Backoff`]
//!   schedule (1, 2, 4, … 60 s, reset on a success).
//!
//! # Idle cost
//!
//! Nothing here polls. The loop ([`RoomSync::run`]) sleeps on three things only: the host's
//! record watch (an entry was written or stored here), the wake of an inbound member frame
//! (a statement or page that needs work, or a member that was heard and may be sent to now) and
//! the due time of a retry that is **owed**: a statement not yet taken by a member, or a pull
//! whose page has not come. With nothing owed it has no timer at all, except in a room whose
//! profile has co-operators: there the creator and the co-operators that were not heard for
//! [`PROBE_INTERVAL`] are sent this host's statement, so an absent one is seen to be absent
//! (see `presence`). At start it looks once at
//! every room on disk; with rooms off it does nothing, and the first record change or inbound
//! frame after the switch is turned on wakes it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::admission::RoomAuthority;
use super::body::BodyAsk;
use super::evidence::{HeadRef, VerifiedHeads, sign_heads, verify_heads};
use super::fold::MemberState;
use super::link::{Announced, Backoff, RoomLink, SEND_WAIT, SendError, ingest_all, serve_page};
use super::local::RoomHost;
use super::object::{EntryHash, FeedKey, RoomId};
use super::presence::{PROBE_INTERVAL, Presence, Reach, authority_holders};
use super::profile::Kind;
use super::store::{ROOMS_DIR, RoomStore};
use super::wire::{
    FeedWant, LinkRefusal, MAX_LOCATOR, MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, ObjectBytes, Pull,
    RoomOp, RoomReply, RoomRequest,
};
use crate::domain::models::PeerId;

/// How long a pull waits for its page before it counts as failed: the time one page may take to
/// be sent. A member that takes a pull and sends nothing holds up the room's one catch-up for
/// this long and no longer.
const PAGE_WAIT: Duration = SEND_WAIT;
/// Pages one catch-up with one member asks for at most: a full room, a page at a time, and a
/// few more for causes fetched by hash.
pub const MAX_ROUNDS: u32 = 4_096 + 16;

/// One thing a member is owed, and when it may be tried again.
#[derive(Default)]
struct Duty {
    owed: bool,
    inflight: bool,
    next: Option<Instant>,
    backoff: Backoff,
    /// Failures since the last success: a member that failed least is tried first.
    fails: u32,
}

impl Duty {
    fn due(&self, now: Instant) -> bool {
        self.owed && !self.inflight && self.next.is_none_or(|next| now >= next)
    }

    fn failed(&mut self, now: Instant) {
        self.owed = true;
        self.fails = self.fails.saturating_add(1);
        self.next = Some(now + self.backoff.failed());
    }

    fn succeeded(&mut self) {
        self.backoff.succeeded();
        self.fails = 0;
        self.next = None;
    }
}

/// What this host knows of one other member of one room.
#[derive(Default)]
struct Peer {
    /// This host's newest statement not yet taken by the member.
    announce: Duty,
    /// A catch-up from the member.
    pull: Duty,
    /// The newest statement the member sent, kept in memory only: what it says it holds.
    theirs: Option<VerifiedHeads>,
    /// A pull was sent at this time and its page has not come.
    asked: Option<Instant>,
    /// The last pull could not be sent at all: a frame from the member proves it is reachable,
    /// and only then is that pull due before its backoff. A pull the member answered with a
    /// page that moved nothing is not helped by a frame.
    unreachable: bool,
    /// Pages this catch-up asked for.
    rounds: u32,
    /// A page answered the last pull and moved nothing: the hashes of causes nobody sends were
    /// asked of this member and are not asked again until it says more.
    hashes_spent: bool,
    /// This host left the room (by `leave`, `succession` or `archive`): that entry, and the
    /// entries before it the member lacks, are owed to the member until it takes them.
    handover: Duty,
    /// When this host last asked the member something only to see whether it is there: the
    /// probe of an authority holder that was not heard for [`PROBE_INTERVAL`].
    probed: Option<Instant>,
    /// A probing pull was owed to this member, because no exchange has opened its live gate.
    gate_probed: bool,
}

/// How long after its last entry (`leave`, `succession` or `archive`) a host keeps trying to
/// hand it over: the card's own day.
const HANDOVER_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;

/// Whether a refusal is the member's last word: it does not count this host a member, or the
/// frame was malformed. Any other (rooms busy, the switch just off, a room not there yet) is a
/// reason of the moment, and what was refused stays owed on the backoff.
fn final_refusal(class: LinkRefusal) -> bool {
    matches!(class, LinkRefusal::NotMember | LinkRefusal::Malformed)
}

/// This host's own statement for a room: what it attests and the bytes it sends.
struct Statement {
    refs: Vec<HeadRef>,
    bytes: ObjectBytes,
}

#[derive(Default)]
struct Room {
    version: u16,
    statement: Option<Statement>,
    peers: HashMap<PeerId, Peer>,
    /// The first pair of entries that proves each fork this copy holds, by the hash of the
    /// entry off the chain: evidence for everybody.
    forks: HashMap<EntryHash, Vec<ObjectBytes>>,
    /// The members each fork's proof was pushed to: once.
    shown: HashSet<(EntryHash, PeerId)>,
    /// This host left and is handing its last entry over: set when the debts were first written.
    handing_over: bool,
    /// The members this host removed, each owed this host's feed up to the `remove`: they are
    /// no members, so nothing else is sent them. Written from the record, so it survives a
    /// restart.
    removed: HashMap<PeerId, Duty>,
    /// The creator and co-operators of the room other than this host, while it is a current
    /// member of an active room whose profile has them: whom to probe when they go unheard.
    authority: Vec<PeerId>,
}

#[derive(Default)]
struct State {
    rooms: HashMap<RoomId, Room>,
}

enum Job {
    Announce(RoomId, PeerId, u16),
    Pull(RoomId, PeerId, u16),
    /// The two entries of a fork, pushed to a member that does not name them.
    Evidence(RoomId, PeerId, u16, EntryHash, Vec<ObjectBytes>),
    /// This host's own last entry (`leave`, `succession` or `archive`), pushed to a member that
    /// was current when it left.
    /// The last flag says the debt is the one kept for a removed or restored member, not the
    /// one every current member is owed.
    Handover(RoomId, PeerId, u16, bool),
}

fn earlier(soonest: &mut Option<Instant>, at: Instant) {
    *soonest = Some(soonest.map_or(at, |held| held.min(at)));
}

/// The sync half of a host: its statements, its catch-ups and what it serves.
pub struct RoomSync {
    pub(super) host: Arc<RoomHost>,
    pub(super) link: Arc<RoomLink>,
    local: PeerId,
    state: Mutex<State>,
    /// What this host has observed of each member's reach; read by surfaces only.
    presence: Arc<Presence>,
    /// Whether the last pass saw rooms on: the edges of the switch are what start and end the
    /// exchange.
    running: AtomicBool,
    /// Bumped to wake the loop; dropping the half ends the loop.
    wake: watch::Sender<u64>,
    pub(super) tasks: TaskTracker,
    /// The bodies going out: one per (room, asker); see `body.rs`.
    pub(super) serving: Mutex<HashSet<(RoomId, PeerId)>>,
}

impl RoomSync {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, link: Arc<RoomLink>) -> Arc<Self> {
        let sync = Arc::new(Self {
            local: link.signer().identity().peer_id.clone(),
            running: AtomicBool::new(host.rooms_enabled()),
            host,
            link,
            state: Mutex::new(State::default()),
            presence: Arc::new(Presence::new()),
            wake: watch::channel(0).0,
            tasks: TaskTracker::new(),
            serving: Mutex::new(HashSet::new()),
        });
        // The host asks for bodies through this half, which owns the link; held weakly, so the
        // two never keep each other alive.
        let held: Weak<Self> = Arc::downgrade(&sync);
        let ask: Weak<dyn BodyAsk> = held;
        sync.host.bind_body_ask(ask);
        sync
    }

    /// What this host has observed of the members' reach: for the surfaces that show it.
    #[must_use]
    pub fn presence(&self) -> &Arc<Presence> {
        &self.presence
    }

    /// Record what a send to `peer` shows of its reach: an answer, a refusal or a page that
    /// came back proves it is there; a transport that failed, a wait that ran out or no answer
    /// at all is a failed probe. Anything that never left this host says nothing.
    fn observe<T>(&self, room: &RoomId, peer: &PeerId, sent: &Result<T, SendError>) {
        match sent {
            Ok(_) | Err(SendError::NotTaken(_) | SendError::BadAnswer) => {
                self.note(room, peer, Presence::heard);
            }
            Err(SendError::Transport(_) | SendError::TimedOut | SendError::Unanswered) => {
                self.note(room, peer, Presence::failed);
            }
            Err(_) => {}
        }
    }

    /// Record one observation of `peer`. A change from reachable-or-unknown to unreachable, or
    /// back, is what can move a room's standing, so it wakes the open doors once: the same
    /// generation every other change of the room bumps, and no timer.
    fn note(
        &self,
        room: &RoomId,
        peer: &PeerId,
        observation: fn(&Presence, &RoomId, &PeerId, Instant),
    ) {
        let now = self.link.clock().now();
        let away = || {
            matches!(
                self.presence.reach(room, peer, now),
                Reach::Unreachable { .. }
            )
        };
        let before = away();
        observation(&self.presence, room, peer, now);
        if before != away() {
            self.host.invites_changed();
        }
    }

    fn nudge(&self) {
        self.wake
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Run file work off the async workers. `None` when the worker was lost.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Option<T> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || work(&this)).await.ok()
    }

    /// Wait until every background send started so far has finished.
    pub async fn settled(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }

    // ── the loop ─────────────────────────────────────────────────────────────────────────────

    /// Look at every room on disk once: sign and announce the statement of each. Rooms off: no
    /// room is read.
    pub async fn start(self: &Arc<Self>) {
        if !self.host.rooms_enabled() {
            self.halt();
            return;
        }
        self.running.store(true, Ordering::Release);
        // Nothing stored from here on wakes anybody until the exchange with its author has
        // brought this host up to date.
        self.host.live().close_all();
        let rooms = self
            .blocking(|this| stored_rooms(&this.host))
            .await
            .unwrap_or_default();
        self.blocking(move |this| {
            // Members of these rooms may send at once: the hint that admits them is built
            // before this host asks anybody for anything.
            this.host.refresh_members();
            for room in &rooms {
                this.refresh(room, true);
            }
        })
        .await;
        self.drive();
    }

    /// One pass: sign the statement of every room whose copy moved, then start every send and
    /// pull that is due. Tests call it with an injected clock; the loop calls it on a wake.
    pub async fn cycle(self: &Arc<Self>) {
        if !self.host.rooms_enabled() {
            self.halt();
            return;
        }
        if !self.running.load(Ordering::Acquire) {
            // The switch went on: every stored room states its heads and asks, as after a start.
            self.start().await;
            return;
        }
        let mut rooms: HashSet<RoomId> = self.host.cached_rooms().into_iter().collect();
        rooms.extend(self.state.lock().rooms.keys().copied());
        self.blocking(move |this| {
            // A change of membership made the hint due: members that were just admitted are
            // not turned away on their first frame.
            if this.host.members_stale() {
                this.host.refresh_members();
            }
            for room in &rooms {
                this.refresh(room, false);
            }
        })
        .await;
        self.drive();
    }

    /// Rooms went off: nothing is owed to anybody and no timer is kept. A pull that was asked
    /// is forgotten, so a late page is refused.
    fn halt(&self) {
        self.running.store(false, Ordering::Release);
        self.host.live().close_all();
        self.state.lock().rooms.clear();
        self.presence.clear();
    }

    /// The loop: start, then wake on a record change, an inbound member frame or the due time
    /// of what is owed, and run a pass. It holds the half weakly and ends when it is dropped.
    pub async fn run(this: Weak<Self>) {
        let Some(sync) = this.upgrade() else {
            return;
        };
        sync.start().await;
        let mut record = sync.host.watch_record();
        let mut wake = sync.wake.subscribe();
        drop(sync);
        loop {
            let delay = match this.upgrade() {
                Some(sync) => sync.next_delay(),
                None => return,
            };
            let due = async {
                match delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                changed = record.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                changed = wake.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = due => {}
            }
            let Some(sync) = this.upgrade() else {
                return;
            };
            sync.cycle().await;
        }
    }

    /// How long until the earliest retry that is owed. `None` when nothing is owed with a time,
    /// and with rooms off.
    ///
    /// A room whose one catch-up is going (a pull being sent, or a ticket open) contributes the
    /// end of that ticket only: the retries of the other members cannot start before it, so
    /// their times are no reason to wake.
    fn next_delay(&self) -> Option<Duration> {
        if !self.host.rooms_enabled() {
            return None;
        }
        let now = self.link.clock().now();
        let mut soonest = None;
        let state = self.state.lock();
        for (id, room) in &state.rooms {
            // The probe of an authority holder is the one timer an idle room keeps.
            if room.statement.is_some() {
                for holder in &room.authority {
                    if let Some(duties) = room.peers.get(holder) {
                        earlier(&mut soonest, self.probe_due(id, holder, duties.probed, now));
                    }
                }
            }
            let mut open = false;
            for duties in room.removed.values() {
                if duties.owed
                    && !duties.inflight
                    && let Some(next) = duties.next
                {
                    earlier(&mut soonest, next);
                }
            }
            for peer in room.peers.values() {
                if peer.announce.owed
                    && !peer.announce.inflight
                    && let Some(next) = peer.announce.next
                {
                    earlier(&mut soonest, next);
                }
                if peer.handover.owed
                    && !peer.handover.inflight
                    && let Some(next) = peer.handover.next
                {
                    earlier(&mut soonest, next);
                }
                if peer.pull.inflight {
                    open = true;
                }
                if let Some(asked) = peer.asked {
                    open = true;
                    earlier(&mut soonest, asked + PAGE_WAIT);
                }
            }
            if open {
                continue;
            }
            for peer in room.peers.values() {
                if peer.pull.owed
                    && let Some(next) = peer.pull.next
                {
                    earlier(&mut soonest, next);
                }
            }
        }
        soonest.map(|at| at.saturating_duration_since(now))
    }

    /// When the authority holder `peer` is next to be asked whether it is there: a probe
    /// interval after it was last heard or last asked, at once if neither ever happened.
    fn probe_due(
        &self,
        room: &RoomId,
        peer: &PeerId,
        probed: Option<Instant>,
        now: Instant,
    ) -> Instant {
        [probed, self.presence.last_heard(room, peer)]
            .into_iter()
            .flatten()
            .max()
            .map_or(now, |at| at + PROBE_INTERVAL)
    }

    // ── this host's own statement ────────────────────────────────────────────────────────────

    /// Bring this host's statement of `room` up to date, and the list of members it is owed to.
    /// Blocking. A statement is signed when the copy's heads differ from the last one's, or when
    /// `force` says a reconnect needs a fresh one.
    fn refresh(&self, room: &RoomId, force: bool) {
        let me = self.local.clone();
        let read = self.host.with_room_mut(room, |store| {
            let projection = store.projected();
            let current = projection.current_member(&me).is_some();
            // When this host's own membership ended by its own last act (`leave`, `succession`
            // or `archive`): the debt of handing that entry over starts then.
            let left_at = projection
                .members()
                .iter()
                .rev()
                .find(|member| member.peer == me)
                .and_then(|member| {
                    let key = FeedKey {
                        author: me.clone(),
                        membership: member.membership,
                    };
                    store
                        .feed(&key)
                        .filter(|entry| ends_membership(entry.entry().kind))
                        .last()
                        .map(|entry| entry.entry().at_ms)
                });
            // The members this host removed, with the time of the `remove`: each is owed it.
            let removed: Vec<(PeerId, u64)> = projection
                .members()
                .iter()
                .filter_map(|member| match member.state {
                    MemberState::Removed { entry } => {
                        let held = store.set().get(&entry)?;
                        (held.entry().author == me)
                            .then(|| (member.peer.clone(), held.entry().at_ms))
                    }
                    _ => None,
                })
                .chain(projection.restorations().iter().filter_map(|restored| {
                    // A member the record gives back after a removal a withdrawal voided: the
                    // host that wrote the withdrawal owes it that entry, since the member's
                    // own copy shows it removed and asks nobody for anything.
                    let held = store.set().get(&restored.withdrawal)?;
                    (held.entry().author == me)
                        .then(|| (restored.member.clone(), held.entry().at_ms))
                }))
                .collect();
            let members: Vec<PeerId> = projection
                .members()
                .iter()
                .filter(|member| member.state == MemberState::Current && member.peer != me)
                .map(|member| member.peer.clone())
                .collect();
            Ok((
                current,
                members,
                store.head_refs(),
                projection.version(),
                fork_pairs(store),
                left_at,
                authority_holders(projection, &me),
                removed,
            ))
        });
        let Ok((current, members, refs, version, forks, left_at, holders, removed)) = read else {
            return;
        };
        let now_ms = u64::try_from(self.host.now_ms()).unwrap_or_default();
        let due = {
            let mut state = self.state.lock();
            let held = state.rooms.entry(*room).or_default();
            held.version = version;
            held.forks = forks;
            held.authority = if current { holders } else { Vec::new() };
            // What this host owes a member it removed lives for the day of the card, and is
            // found again in the record after a restart.
            held.removed.retain(|peer, _| {
                removed.iter().any(|(gone, at)| {
                    gone == peer && now_ms < at.saturating_add(HANDOVER_WINDOW_MS)
                })
            });
            for (gone, at) in &removed {
                if now_ms < at.saturating_add(HANDOVER_WINDOW_MS) {
                    held.removed.entry(gone.clone()).or_insert_with(|| Duty {
                        owed: true,
                        ..Duty::default()
                    });
                }
            }
            if current {
                held.peers.retain(|peer, _| members.contains(peer));
                for member in &members {
                    let duties = held.peers.entry(member.clone()).or_default();
                    // A host whose agent listens must find out, with each member, that it
                    // is up to date before what the member says may wake the agent: a
                    // member that has nothing new to say would never open its gate.
                    if self.host.listening()
                        && !duties.gate_probed
                        && !self.host.live().is_open(room, member)
                    {
                        duties.gate_probed = true;
                        duties.pull.owed = true;
                    }
                }
                // A creator that archived the room is still a member, but its last word is
                // said: like a `leave`, the `archive` is owed to everyone until each has it, in
                // case this host stops at once.
                if left_at.is_some_and(|at| now_ms < at.saturating_add(HANDOVER_WINDOW_MS)) {
                    for member in &members {
                        let duties = held.peers.entry(member.clone()).or_default();
                        if !held.handing_over {
                            duties.handover.owed = true;
                        }
                    }
                    held.handing_over = true;
                } else {
                    held.handing_over = false;
                }
            } else if left_at.is_some_and(|at| now_ms < at.saturating_add(HANDOVER_WINDOW_MS)) {
                // This host left: it attests nothing and asks nothing, and owes its `leave` to
                // every member that was current when it went, until each has taken it.
                held.peers.retain(|peer, _| members.contains(peer));
                for member in &members {
                    let duties = held.peers.entry(member.clone()).or_default();
                    if !held.handing_over {
                        duties.handover.owed = true;
                    }
                }
                held.handing_over = true;
            } else {
                held.handing_over = false;
                // A read-only copy attests nothing and sends nothing.
                held.peers.clear();
            }
            current
                && (force
                    || held
                        .statement
                        .as_ref()
                        .is_none_or(|statement| statement.refs != refs))
        };
        if !due {
            return;
        }
        let at_ms = u64::try_from(self.host.now_ms()).unwrap_or_default();
        let Ok(signed) = sign_heads(self.link.signer(), *room, refs.clone(), at_ms) else {
            return;
        };
        let Ok(verified) = verify_heads(signed.as_bytes()) else {
            return;
        };
        if let Err(error) = self
            .host
            .with_room_mut(room, |store| store.record_heads(verified.clone()))
        {
            tracing::debug!(%error, "shared room: this host's own statement was not kept");
        }
        let Ok(bytes) = ObjectBytes::statement(signed.as_bytes().to_vec()) else {
            return;
        };
        let mut state = self.state.lock();
        let held = state.rooms.entry(*room).or_default();
        held.statement = Some(Statement { refs, bytes });
        for peer in held.peers.values_mut() {
            peer.announce.owed = true;
        }
    }

    // ── starting what is due ─────────────────────────────────────────────────────────────────

    fn drive(self: &Arc<Self>) {
        let now = self.link.clock().now();
        let mut jobs = Vec::new();
        {
            let mut state = self.state.lock();
            for (room, held) in &mut state.rooms {
                let Room {
                    version,
                    statement,
                    peers,
                    forks,
                    shown,
                    handing_over: _,
                    removed,
                    authority,
                } = held;
                // An authority holder that was not heard for a while is asked something, so a
                // creator that went away is seen to be away. The probe is an announce of this
                // host's own statement: what the member answers, or fails to, is the sighting.
                if statement.is_some() {
                    for holder in authority.iter() {
                        if let Some(duties) = peers.get_mut(holder)
                            && self.probe_due(room, holder, duties.probed, now) <= now
                        {
                            duties.probed = Some(now);
                            duties.announce.owed = true;
                        }
                    }
                }
                // The proof of a fork goes once to every member that does not name it, so a
                // fork that lands on one host is known to all of them.
                for (off_chain, entries) in forks.iter() {
                    for (peer, duties) in peers.iter() {
                        let names = duties.theirs.as_ref().is_some_and(|theirs| {
                            theirs.refs().iter().any(|head| head.entry == *off_chain)
                        });
                        if !names && shown.insert((*off_chain, peer.clone())) {
                            jobs.push(Job::Evidence(
                                *room,
                                peer.clone(),
                                *version,
                                *off_chain,
                                entries.clone(),
                            ));
                        }
                    }
                }
                // A pull whose page never came (lost, dropped or replaced on its way) is asked
                // again after the member's backoff: the wait is a failure like any other.
                for (peer, duties) in peers.iter_mut() {
                    let lost = duties
                        .asked
                        .is_some_and(|asked| now.saturating_duration_since(asked) >= PAGE_WAIT);
                    if lost && !duties.pull.inflight {
                        duties.asked = None;
                        duties.pull.failed(now);
                        self.host.live().close(room, peer);
                    }
                }
                // One catch-up at a time per room: the pages of two members would carry the
                // same entries twice.
                let pulling = peers.values().any(|duties| {
                    duties.pull.inflight
                        || duties
                            .asked
                            .is_some_and(|asked| now.saturating_duration_since(asked) < PAGE_WAIT)
                });
                for (peer, duties) in removed.iter_mut() {
                    if duties.due(now) {
                        duties.owed = false;
                        duties.inflight = true;
                        jobs.push(Job::Handover(*room, peer.clone(), *version, true));
                    }
                }
                for (peer, duties) in peers.iter_mut() {
                    if duties.handover.due(now) {
                        duties.handover.owed = false;
                        duties.handover.inflight = true;
                        jobs.push(Job::Handover(*room, peer.clone(), *version, false));
                    }
                    if statement.is_some() && duties.announce.due(now) {
                        duties.announce.owed = false;
                        duties.announce.inflight = true;
                        jobs.push(Job::Announce(*room, peer.clone(), *version));
                    }
                }
                // The member that failed least is asked first. The ticket is open from the
                // moment the pull is sent, so a page that overtakes its own acknowledgement
                // is still the answer.
                let chosen = if pulling {
                    None
                } else {
                    peers
                        .iter()
                        .filter(|(_, duties)| duties.pull.due(now))
                        .min_by_key(|(peer, duties)| (duties.pull.fails, (*peer).clone()))
                        .map(|(peer, _)| peer.clone())
                };
                if let Some(peer) = chosen
                    && let Some(duties) = peers.get_mut(&peer)
                {
                    duties.pull.inflight = true;
                    duties.asked = Some(now);
                    jobs.push(Job::Pull(*room, peer, *version));
                }
            }
        }
        for job in jobs {
            let this = Arc::clone(self);
            self.tasks.spawn(async move {
                match job {
                    Job::Announce(room, peer, version) => this.announce(room, peer, version).await,
                    Job::Pull(room, peer, version) => this.pull(room, peer, version).await,
                    Job::Handover(room, peer, version, kept) => {
                        this.hand_over(room, peer, version, kept).await;
                    }
                    // A proof that could not be sent is owed again on the member's statement
                    // backoff, not by a pass of its own.
                    Job::Evidence(room, peer, version, off_chain, entries) => {
                        this.show(room, peer, version, off_chain, entries).await;
                        return;
                    }
                }
                this.nudge();
            });
        }
    }

    /// Push the two entries that prove a fork to `peer`.
    async fn show(
        self: &Arc<Self>,
        room: RoomId,
        peer: PeerId,
        version: u16,
        off_chain: EntryHash,
        entries: Vec<ObjectBytes>,
    ) {
        let request = RoomRequest {
            version,
            room,
            to: peer.clone(),
            op: RoomOp::Push { entries },
        };
        let sent = match self.link.route(&request).await {
            Ok(route) => self.link.send(&route, request).await,
            Err(error) => Err(error),
        };
        if sent.is_err() {
            let now = self.link.clock().now();
            let mut state = self.state.lock();
            if let Some(held) = state.rooms.get_mut(&room) {
                held.shown.remove(&(off_chain, peer.clone()));
                if let Some(duties) = held.peers.get_mut(&peer) {
                    duties.announce.failed(now);
                }
            }
        }
    }

    /// Push this host's last word to `peer`: the entry that ended its membership or closed the
    /// room (`leave`, `succession` or `archive`) to a member that stays, or the `remove` (or the
    /// withdrawal that restored it) to the member it concerns, with the causes of it the member
    /// lacks, as far as the member's last statements say. Taken, or refused because the member
    /// no longer counts this host in, ends the duty; anything else is owed again on the backoff.
    async fn hand_over(self: &Arc<Self>, room: RoomId, peer: PeerId, version: u16, kept: bool) {
        let me = self.local.clone();
        let whom = peer.clone();
        let payload = self
            .blocking(move |this| {
                this.host
                    .read_room(&room, |store| handover_for(store, &me, &whom))
                    .ok()
            })
            .await
            .flatten();
        let done = match payload {
            None => false,
            Some(pushes) => {
                // Each push in causal order; the duty ends with the last taken, or the member
                // refusing for good.
                let mut done = true;
                for entries in pushes {
                    let request = RoomRequest {
                        version,
                        room,
                        to: peer.clone(),
                        op: RoomOp::Push { entries },
                    };
                    let sent = match self.link.route_handover(&request).await {
                        Ok(route) => self.link.send_handover(&route, request).await,
                        Err(error) => Err(error),
                    };
                    match sent {
                        Ok(RoomReply::Accepted) => {}
                        Ok(RoomReply::Refused(LinkRefusal::NotMember)) => break,
                        _ => {
                            done = false;
                            break;
                        }
                    }
                }
                done
            }
        };
        let now = self.link.clock().now();
        let mut state = self.state.lock();
        if let Some(held) = state.rooms.get_mut(&room) {
            let duties = if kept {
                held.removed.get_mut(&peer)
            } else {
                held.peers.get_mut(&peer).map(|member| &mut member.handover)
            };
            if let Some(duties) = duties {
                duties.inflight = false;
                if done {
                    duties.owed = false;
                    duties.succeeded();
                } else {
                    duties.failed(now);
                }
            }
        }
    }

    async fn announce(self: &Arc<Self>, room: RoomId, peer: PeerId, version: u16) {
        let statement = self
            .state
            .lock()
            .rooms
            .get(&room)
            .and_then(|held| held.statement.as_ref())
            .map(|statement| statement.bytes.clone());
        let taken = match statement {
            None => false,
            // Taken, or refused for good. A refusal for a reason of the moment is owed again.
            Some(bytes) => {
                let sent = self.link.announce_heads(room, version, &peer, bytes).await;
                self.observe(&room, &peer, &sent);
                match sent {
                    Ok(Announced::Sent(RoomReply::Refused(class))) => final_refusal(class),
                    Ok(_) => true,
                    Err(_) => false,
                }
            }
        };
        let now = self.link.clock().now();
        let mut state = self.state.lock();
        if let Some(duties) = state
            .rooms
            .get_mut(&room)
            .and_then(|held| held.peers.get_mut(&peer))
        {
            duties.announce.inflight = false;
            if taken {
                duties.announce.succeeded();
            } else {
                duties.announce.failed(now);
                self.host.live().close(&room, &peer);
            }
        }
    }

    async fn pull(self: &Arc<Self>, room: RoomId, peer: PeerId, version: u16) {
        let (theirs, with_hashes) = self
            .state
            .lock()
            .rooms
            .get(&room)
            .and_then(|held| held.peers.get(&peer))
            .map_or((None, true), |duties| {
                (duties.theirs.clone(), !duties.hashes_spent)
            });
        let probing = peer.clone();
        let wanted = self
            .blocking(move |this| {
                this.host
                    .read_room(&room, |store| {
                        plan(store, theirs.as_ref(), with_hashes).or_else(|| {
                            (this.host.listening() && !this.host.live().is_open(&room, &probing))
                                .then(|| probe(store, &probing))
                                .flatten()
                        })
                    })
                    .ok()
                    .flatten()
            })
            .await
            .flatten();
        let Some(pull) = wanted else {
            self.settle_pull(&room, &peer, |duties| {
                duties.pull.owed = false;
                duties.asked = None;
                duties.pull.succeeded();
            });
            return;
        };
        let request = RoomRequest {
            version,
            room,
            to: peer.clone(),
            op: RoomOp::Pull(pull),
        };
        let sent = match self.link.route(&request).await {
            Ok(route) => self.link.send(&route, request).await,
            Err(error) => Err(error),
        };
        self.observe(&room, &peer, &sent);
        let now = self.link.clock().now();
        self.settle_pull(&room, &peer, |duties| match sent {
            Ok(RoomReply::Accepted) => {
                // Taken, not answered: the backoff resets when the page comes. A page that
                // overtook this answer has used the ticket already.
                duties.pull.next = None;
                if duties.asked.is_some() {
                    duties.asked = Some(now);
                }
                duties.unreachable = false;
            }
            // The member says it will not serve this host: for good, or for now.
            Ok(RoomReply::Refused(class)) => {
                duties.asked = None;
                duties.unreachable = false;
                if final_refusal(class) {
                    duties.pull.owed = false;
                } else {
                    duties.pull.failed(now);
                    self.host.live().close(&room, &peer);
                }
            }
            Err(_) => {
                duties.pull.failed(now);
                duties.asked = None;
                duties.unreachable = true;
                self.host.live().close(&room, &peer);
            }
        });
    }

    /// End an attempt at a pull and record what became of it.
    fn settle_pull(&self, room: &RoomId, peer: &PeerId, outcome: impl FnOnce(&mut Peer)) {
        let mut state = self.state.lock();
        if let Some(duties) = state
            .rooms
            .get_mut(room)
            .and_then(|held| held.peers.get_mut(peer))
        {
            duties.pull.inflight = false;
            outcome(duties);
        }
    }

    // ── what arrives ─────────────────────────────────────────────────────────────────────────

    /// A frame from member `peer` arrived: it is reachable now, so what waited on a backoff
    /// for it is due.
    pub(super) fn heard(&self, room: &RoomId, peer: &PeerId) {
        self.note(room, peer, Presence::heard);
        let woke = {
            let mut state = self.state.lock();
            let Some(duties) = state
                .rooms
                .get_mut(room)
                .and_then(|held| held.peers.get_mut(peer))
            else {
                return;
            };
            let announce = duties.announce.next.take();
            let pull = if duties.unreachable {
                duties.pull.next.take()
            } else {
                None
            };
            announce.is_some() || pull.is_some()
        };
        if woke {
            self.nudge();
        }
    }

    /// A head statement: verified, bound to this room, kept under its attester when that is the
    /// creator or a member a held join names, and acted on: entries it names that this copy
    /// lacks are pulled from the sender, and a sender that lacks entries this copy holds is
    /// sent this host's statement.
    pub(super) async fn on_heads(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        statement: ObjectBytes,
    ) -> RoomReply {
        let judged = self
            .blocking(move |this| this.take_heads(&from, &room, statement.as_bytes()))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match judged {
            Ok(()) => {
                self.nudge();
                RoomReply::Accepted
            }
            Err(refusal) => RoomReply::Refused(refusal),
        }
    }

    fn take_heads(&self, from: &PeerId, room: &RoomId, bytes: &[u8]) -> Result<(), LinkRefusal> {
        let heads = verify_heads(bytes).map_err(|_| LinkRefusal::Malformed)?;
        if heads.room() != room {
            return Err(LinkRefusal::Malformed);
        }
        // This host's own statement, forwarded back, says nothing new.
        if *heads.attester() == self.local {
            return Ok(());
        }
        let held_already = {
            let mut state = self.state.lock();
            let duties = state
                .rooms
                .entry(*room)
                .or_default()
                .peers
                .entry(from.clone())
                .or_default();
            duties
                .theirs
                .as_ref()
                .is_some_and(|held| held.hash() == heads.hash())
        };
        if held_already {
            return Ok(());
        }
        let judged = self.host.with_room_mut(room, |store| {
            // Judged before anything is kept, on the fold as it is. A statement that names
            // entries this copy lacks is not evidence yet and costs no write: it is kept when
            // the catch-up has brought them (`on_entries`), once.
            let lacking = plan(store, Some(&heads), true).is_some();
            let behind = store.behind(&heads);
            if !lacking && store.knows(heads.attester()) {
                store.record_heads(heads.clone())?;
            }
            Ok((lacking, behind))
        });
        let (lacking, behind) = judged.map_err(|error| {
            tracing::debug!(%error, "shared room: a head statement could not be judged");
            LinkRefusal::NotAuthorized
        })?;
        let mut state = self.state.lock();
        let duties = state
            .rooms
            .entry(*room)
            .or_default()
            .peers
            .entry(from.clone())
            .or_default();
        // A member cannot speed up its own retries by announcing more: its backoff is cleared
        // only when the last pull could not be sent at all, and a statement that says more
        // than the last starts the page count again.
        let news = duties
            .theirs
            .as_ref()
            .is_none_or(|held| heads.replaces(held));
        if news {
            // What the member says now may name what it sends: its hashes are asked again.
            duties.hashes_spent = false;
        }
        if lacking {
            duties.pull.owed = true;
            if news {
                duties.rounds = 0;
                if duties.unreachable {
                    duties.pull.next = None;
                }
            }
        }
        if behind && heads.attester() == from {
            duties.announce.owed = true;
        }
        // A statement that names nothing this host lacks, with no pull owed to the member or
        // going: this host is live with it.
        if !lacking && !duties.pull.owed && !duties.pull.inflight && duties.asked.is_none() {
            self.host.live().open(room, from);
        }
        if duties
            .theirs
            .as_ref()
            .is_none_or(|held| !held.replaces(&heads))
        {
            duties.theirs = Some(heads);
        }
        Ok(())
    }

    /// Entries a member pushed: stored when valid. Entries that wait for causes this copy lacks
    /// are asked of the member that pushed them.
    pub(super) async fn on_push(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        entries: Vec<ObjectBytes>,
    ) -> RoomReply {
        let host = Arc::clone(&self.host);
        let stored = tokio::task::spawn_blocking(move || ingest_all(&host, room, &entries))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match stored {
            Ok(got) => {
                if got.parked > 0 {
                    self.want(&room, &from);
                    // The causes of what waits may be held by any member: a pusher that is no
                    // member any more (one that left) cannot be asked for them.
                    let mut state = self.state.lock();
                    if let Some(held) = state.rooms.get_mut(&room) {
                        for (peer, duties) in &mut held.peers {
                            if *peer != from {
                                duties.pull.owed = true;
                            }
                        }
                    }
                }
                if got.progress() {
                    // What an attached client shows of the room changed.
                    self.host.invites_changed();
                }
                RoomReply::Accepted
            }
            Err(refusal) => RoomReply::Refused(refusal),
        }
    }

    /// A page of history. It is taken only as the answer to a pull this host sent `from` and
    /// has not had answered. A page that moves the copy asks for the next; one that does not
    /// ends the catch-up with that member.
    pub(super) async fn on_entries(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        entries: Vec<ObjectBytes>,
    ) -> RoomReply {
        // The ticket, and what the member's newest statement says it holds.
        let ticket = self
            .state
            .lock()
            .rooms
            .get_mut(&room)
            .and_then(|held| held.peers.get_mut(&from))
            .and_then(|duties| {
                duties
                    .asked
                    .take()
                    .map(|_| (duties.theirs.clone(), !duties.hashes_spent))
            });
        let Some((theirs, with_hashes)) = ticket else {
            return RoomReply::Refused(LinkRefusal::NotAuthorized);
        };
        let host = Arc::clone(&self.host);
        let (stored, behind) = tokio::task::spawn_blocking(move || {
            let stored = ingest_all(&host, room, &entries);
            let behind = host
                .with_room_mut(&room, |store| {
                    let behind = plan(store, theirs.as_ref(), with_hashes).is_some();
                    if !behind
                        && let Some(heads) = theirs.as_ref()
                        && store.knows(heads.attester())
                    {
                        store.record_heads(heads.clone())?;
                    }
                    Ok(behind)
                })
                .unwrap_or(false);
            (stored, behind)
        })
        .await
        .unwrap_or((Err(LinkRefusal::NotAuthorized), false));
        let reply = match &stored {
            Ok(_) => RoomReply::Accepted,
            Err(refusal) => RoomReply::Refused(*refusal),
        };
        let progressed = stored.is_ok_and(|got| got.progress());
        if progressed {
            // What an attached client shows of the room changed.
            self.host.invites_changed();
        }
        let now = self.link.clock().now();
        {
            let mut state = self.state.lock();
            if let Some(duties) = state
                .rooms
                .get_mut(&room)
                .and_then(|held| held.peers.get_mut(&from))
            {
                duties.rounds = duties.rounds.saturating_add(1);
                if progressed {
                    duties.hashes_spent = false;
                    duties.pull.owed = behind && duties.rounds < MAX_ROUNDS;
                    duties.pull.succeeded();
                    if !duties.pull.owed {
                        self.host.live().open(&room, &from);
                    }
                } else if behind {
                    // The causes nobody sends were asked once: from here on chains only.
                    duties.hashes_spent = true;
                    // A page that moved nothing while this host is still behind what the member
                    // says it holds is a failed pull: it is asked again on the backoff, and
                    // another member is still a source meanwhile. A quiet member sends no
                    // further statement, so the gap must not be forgotten.
                    duties.pull.failed(now);
                    self.host.live().close(&room, &from);
                } else {
                    duties.pull.owed = false;
                    duties.pull.succeeded();
                    self.host.live().open(&room, &from);
                }
            }
        }
        self.nudge();
        reply
    }

    /// Ask `from` for the causes of the entries waiting here.
    fn want(&self, room: &RoomId, from: &PeerId) {
        {
            let mut state = self.state.lock();
            let duties = state
                .rooms
                .entry(*room)
                .or_default()
                .peers
                .entry(from.clone())
                .or_default();
            duties.pull.owed = true;
            duties.pull.next = None;
            duties.rounds = 0;
        }
        self.nudge();
    }

    /// Answer a pull with a page of the room's history as a frame of its own, sent after the
    /// pull itself has been answered. The page is of this one room, and goes only to a current
    /// member, judged when it is sent.
    pub(super) async fn serve(
        &self,
        room: RoomId,
        version: u16,
        asker: PeerId,
        pull: Pull,
    ) -> RoomReply {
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

/// The pull that asks `member` for what follows its own feed here: nothing is lacking, and the
/// exchange is what opens the live gate.
fn probe(store: &RoomStore, member: &PeerId) -> Option<Pull> {
    let projection = store.projected();
    let held = projection.current_member(member)?;
    let key = FeedKey {
        author: member.clone(),
        membership: held.membership,
    };
    let next = store
        .feed(&key)
        .last()
        .map_or(0, |entry| entry.entry().seq.saturating_add(1));
    Some(Pull {
        feeds: vec![FeedWant {
            feed: key,
            from_seq: next,
            locator: Vec::new(),
        }],
        hashes: Vec::new(),
        max_objects: u16::try_from(MAX_PAGE_OBJECTS).unwrap_or(u16::MAX),
        max_bytes: u32::try_from(MAX_PAGE_BYTES).unwrap_or(u32::MAX),
    })
}

/// The first pair of entries that proves each fork of `store`, by the hash of the entry off the
/// chain: the entry of the lowest `seq` held off the chain of a feed, and the entry the chain
/// has at that `seq`. Evidence for everybody (see [`Room::forks`]).
fn fork_pairs(store: &RoomStore) -> HashMap<EntryHash, Vec<ObjectBytes>> {
    let mut lowest: HashMap<FeedKey, &super::object::VerifiedEntry> = HashMap::new();
    for entry in store.fork_evidence() {
        let key = entry.feed_key();
        let better = lowest
            .get(&key)
            .is_none_or(|held| (entry.entry().seq, entry.hash()) < (held.entry().seq, held.hash()));
        if better {
            lowest.insert(key, entry);
        }
    }
    lowest
        .into_iter()
        .filter_map(|(key, off_chain)| {
            let on_chain = store.feed_from(&key, off_chain.entry().seq).next()?;
            if on_chain.hash() == off_chain.hash() {
                return None;
            }
            let pair = vec![
                ObjectBytes::entry(on_chain.bytes().to_vec()).ok()?,
                ObjectBytes::entry(off_chain.bytes().to_vec()).ok()?,
            ];
            Some((off_chain.hash(), pair))
        })
        .collect()
}

/// The entries of `key` this copy holds that tell a member where this copy's branches of the
/// feed meet its own: for the chain and for every other branch, the head and then the entries
/// 1, 2, 4, 8, … below it down to the first of the feed. At most [`MAX_LOCATOR`], the chain's
/// first.
fn locator_of(store: &RoomStore, key: &FeedKey, tip: Option<u64>) -> Vec<EntryHash> {
    let mut found: Vec<EntryHash> = Vec::new();
    if let Some(tip) = tip {
        let mut seqs = vec![tip];
        let mut step = 1u64;
        while step <= tip && seqs.len() < 12 {
            seqs.push(tip - step);
            step = step.saturating_mul(2);
        }
        if seqs.last() != Some(&0) {
            seqs.push(0);
        }
        found.extend(
            seqs.into_iter()
                .filter_map(|seq| store.feed_from(key, seq).next().map(|entry| entry.hash())),
        );
    }
    // Every other branch: the entries off the chain of this feed that no other cites as `prev`.
    let off: HashMap<EntryHash, &super::object::VerifiedEntry> = store
        .fork_evidence()
        .filter(|entry| entry.feed_key() == *key)
        .map(|entry| (entry.hash(), entry))
        .collect();
    let cited: HashSet<EntryHash> = off
        .values()
        .filter_map(|entry| entry.entry().prev)
        .collect();
    let mut heads: Vec<&super::object::VerifiedEntry> = off
        .values()
        .copied()
        .filter(|entry| !cited.contains(&entry.hash()))
        .collect();
    heads.sort_by_key(|entry| (std::cmp::Reverse(entry.entry().seq), entry.hash()));
    for head in heads {
        let mut branch = vec![head.hash()];
        let mut at = head;
        // Down the branch to where it leaves the entries held off the chain.
        while let Some(prev) = at.entry().prev {
            match off.get(&prev) {
                Some(&entry) => {
                    branch.push(prev);
                    at = entry;
                }
                None => break,
            }
        }
        let mut step = 1usize;
        found.push(branch[0]);
        while step < branch.len() && found.len() < MAX_LOCATOR {
            found.push(branch[step]);
            step = step.saturating_mul(2);
        }
        if let Some(root) = branch.last() {
            found.push(*root);
        }
    }
    let mut seen = HashSet::new();
    found.retain(|hash| seen.insert(*hash));
    found.truncate(MAX_LOCATOR);
    found
}

/// Whether an entry of this kind, written by a host, ends that host's membership: its own
/// `leave`, the creator's `succession` (the former creator leaves) and its `archive` (the room
/// is closed and the creator goes). The author of such an entry is no member to pull from
/// afterwards, so the entry is pushed to everyone (see [`handover_for`]).
fn ends_membership(kind: Kind) -> bool {
    matches!(kind, Kind::Leave | Kind::Succession | Kind::Archive)
}

/// The entries this host owes `peer` when its last word to the room is the entry that ended its
/// membership or closed the room (`leave`, `succession` or `archive`: owed to every member that
/// stays), a `remove` it wrote (owed to the member it removed, whoever the remover is) or the
/// withdrawal that gave a member back after a removal it voided (owed to that member): the
/// causal past of that entry, and the entry, that `peer`'s newest statements do not say it
/// holds, in causal order (every cause before its effect, so none waits for another) and in
/// pushes of one page each. Everything in it was written while `peer` was a member, and
/// nothing else is ever sent. Nothing when this host owes `peer` none.
fn handover_for(store: &RoomStore, me: &PeerId, peer: &PeerId) -> Vec<Vec<ObjectBytes>> {
    let projection = store.projected();
    let Some(member) = projection
        .members()
        .iter()
        .rev()
        .find(|member| member.peer == *me)
    else {
        return Vec::new();
    };
    let removal = projection
        .members()
        .iter()
        .rev()
        .find(|held| held.peer == *peer)
        .and_then(|held| match held.state {
            MemberState::Removed { entry } => store.set().get(&entry),
            _ => None,
        })
        .filter(|entry| entry.entry().author == *me);
    // The withdrawal that gave `peer` back after a removal it voided, when this host wrote it.
    let restoration = projection
        .restorations()
        .iter()
        .find(|restored| restored.member == *peer)
        .and_then(|restored| store.set().get(&restored.withdrawal))
        .filter(|entry| entry.entry().author == *me);
    let ending = match removal.or(restoration) {
        Some(entry) => entry,
        None => {
            let key = FeedKey {
                author: me.clone(),
                membership: member.membership,
            };
            match store
                .feed(&key)
                .filter(|entry| ends_membership(entry.entry().kind))
                .last()
            {
                Some(last) => last,
                None => return Vec::new(),
            }
        }
    };
    // What `peer` says it holds: the highest position it named of each feed.
    let mut stated: HashMap<FeedKey, u64> = HashMap::new();
    for head in store
        .set()
        .heads()
        .filter(|heads| heads.attester() == peer)
        .flat_map(|heads| heads.refs().iter())
    {
        let key = FeedKey {
            author: head.author.clone(),
            membership: head.membership,
        };
        let seq = stated.entry(key).or_insert(head.seq);
        *seq = (*seq).max(head.seq);
    }
    if stated
        .get(&ending.feed_key())
        .is_some_and(|seq| ending.entry().seq <= *seq)
    {
        return Vec::new();
    }
    push_pages(store, ending, |entry| {
        stated
            .get(&entry.feed_key())
            .is_some_and(|seq| entry.entry().seq <= *seq)
    })
}

/// `ending` and the causes of it that `held` says the receiver lacks (the genesis is always
/// held), in causal order and in pushes of one page each: every cause before its effect, so
/// none waits for another.
pub(super) fn push_pages(
    store: &RoomStore,
    ending: &super::object::VerifiedEntry,
    held: impl Fn(&super::object::VerifiedEntry) -> bool,
) -> Vec<Vec<ObjectBytes>> {
    let held_by_peer = |entry: &super::object::VerifiedEntry| {
        entry.hash() == store.genesis().hash() || held(entry)
    };
    // Post-order walk of the causes the member lacks: each entry after everything it rests on.
    let mut order: Vec<&super::object::VerifiedEntry> = Vec::new();
    let mut seen: HashSet<EntryHash> = HashSet::new();
    let mut stack = vec![(ending, false)];
    while let Some((entry, expanded)) = stack.pop() {
        if expanded {
            order.push(entry);
            continue;
        }
        if !seen.insert(entry.hash()) || (held_by_peer(entry) && entry.hash() != ending.hash()) {
            continue;
        }
        stack.push((entry, true));
        let causes = entry.entry().prev.iter().chain(entry.entry().deps.iter());
        for cause in causes {
            if let Some(held) = store.set().get(cause) {
                stack.push((held, false));
            }
        }
    }
    let mut pushes: Vec<Vec<ObjectBytes>> = Vec::new();
    let mut page: Vec<ObjectBytes> = Vec::new();
    let mut bytes = 0;
    for entry in order {
        let Ok(object) = ObjectBytes::entry(entry.bytes().to_vec()) else {
            continue;
        };
        if page.len() == MAX_PAGE_OBJECTS || bytes + entry.bytes().len() > MAX_PAGE_BYTES {
            pushes.push(std::mem::take(&mut page));
            bytes = 0;
        }
        bytes += entry.bytes().len();
        page.push(object);
    }
    if !page.is_empty() {
        pushes.push(page);
    }
    pushes
}

/// What this copy lacks, judged by what `theirs` says its attester holds and by the causes of
/// the entries waiting here: the pull that asks for it. `None` when nothing is lacking.
///
/// A head this copy holds, on its chain or off it, asks for nothing. A head it does not hold
/// asks for its feed with a [`locator`](FeedWant::locator), so the member answers from where
/// the branches meet. A feed this copy holds fork evidence of is asked for only while some
/// entry waits for a cause: its later entries are void, and the traffic ends with the
/// proof, not with the whole of a branch nobody needs. While an entry waits, the feed is asked
/// from the common point on, since the cause may be any entry of it, and a hash alone would
/// peel one entry of a branch per page.
pub(super) fn plan(
    store: &RoomStore,
    theirs: Option<&VerifiedHeads>,
    with_hashes: bool,
) -> Option<Pull> {
    let cited: Vec<EntryHash> = store
        .pull_for(None)
        .map(|pull| pull.hashes)
        .unwrap_or_default();
    let forked: HashSet<FeedKey> = store
        .fork_evidence()
        .map(super::object::VerifiedEntry::feed_key)
        .collect();
    let tips: HashMap<FeedKey, u64> = store
        .head_refs()
        .into_iter()
        .map(|head| {
            (
                FeedKey {
                    author: head.author,
                    membership: head.membership,
                },
                head.seq,
            )
        })
        .collect();
    let mut feeds = Vec::new();
    for head in theirs.map_or(&[][..], VerifiedHeads::refs) {
        if store.set().get(&head.entry).is_some() {
            continue;
        }
        let key = FeedKey {
            author: head.author.clone(),
            membership: head.membership,
        };
        if forked.contains(&key) && cited.is_empty() {
            continue;
        }
        let tip = tips.get(&key).copied();
        feeds.push(FeedWant {
            from_seq: tip.map_or(0, |seq| seq.saturating_add(1)),
            locator: locator_of(store, &key, tip),
            feed: key,
        });
    }
    let hashes = if with_hashes { cited } else { Vec::new() };
    if feeds.is_empty() && hashes.is_empty() {
        return None;
    }
    Some(Pull {
        feeds,
        hashes,
        max_objects: u16::try_from(MAX_PAGE_OBJECTS).unwrap_or(u16::MAX),
        max_bytes: u32::try_from(MAX_PAGE_BYTES).unwrap_or(u32::MAX),
    })
}

/// The rooms in this host's data directory. A directory that is no room's name is skipped.
pub(super) fn stored_rooms(host: &RoomHost) -> Vec<RoomId> {
    let Ok(rooms) = std::fs::read_dir(host.data_dir().join(ROOMS_DIR)) else {
        return Vec::new();
    };
    rooms
        .flatten()
        .filter_map(|entry| RoomId::parse(entry.file_name().to_str()?).ok())
        .collect()
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;

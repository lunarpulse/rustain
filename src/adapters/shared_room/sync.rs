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
//! whose page has not come. With nothing owed it has no timer at all. At start it looks once at
//! every room on disk; with rooms off it does nothing, and the first record change or inbound
//! frame after the switch is turned on wakes it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::admission::RoomAuthority;
use super::evidence::{HeadRef, VerifiedHeads, sign_heads, verify_heads};
use super::fold::MemberState;
use super::link::{Backoff, RoomLink, ingest_all, serve_page};
use super::local::RoomHost;
use super::object::RoomId;
use super::store::ROOMS_DIR;
use super::wire::{LinkRefusal, ObjectBytes, Pull, RoomOp, RoomReply, RoomRequest};
use crate::domain::models::PeerId;

/// How long a pull waits for its page before it is asked again.
const PAGE_WAIT: Duration = Duration::from_secs(30);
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
}

impl Duty {
    fn due(&self, now: Instant) -> bool {
        self.owed && !self.inflight && self.next.is_none_or(|next| now >= next)
    }

    fn failed(&mut self, now: Instant) {
        self.owed = true;
        self.next = Some(now + self.backoff.failed());
    }

    fn succeeded(&mut self) {
        self.backoff.succeeded();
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
}

#[derive(Default)]
struct State {
    rooms: HashMap<RoomId, Room>,
}

enum Job {
    Announce(RoomId, PeerId, u16),
    Pull(RoomId, PeerId, u16),
}

fn earlier(soonest: &mut Option<Instant>, at: Instant) {
    *soonest = Some(soonest.map_or(at, |held| held.min(at)));
}

/// The sync half of a host: its statements, its catch-ups and what it serves.
pub struct RoomSync {
    host: Arc<RoomHost>,
    link: Arc<RoomLink>,
    local: PeerId,
    state: Mutex<State>,
    /// Bumped to wake the loop; dropping the half ends the loop.
    wake: watch::Sender<u64>,
    tasks: TaskTracker,
}

impl RoomSync {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, link: Arc<RoomLink>) -> Arc<Self> {
        Arc::new(Self {
            local: link.signer().identity().peer_id.clone(),
            host,
            link,
            state: Mutex::new(State::default()),
            wake: watch::channel(0).0,
            tasks: TaskTracker::new(),
        })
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
            return;
        }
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

    /// How long until the earliest retry that is owed. `None` when nothing is owed with a time.
    fn next_delay(&self) -> Option<Duration> {
        let now = self.link.clock().now();
        let mut soonest = None;
        let state = self.state.lock();
        for peer in state.rooms.values().flat_map(|room| room.peers.values()) {
            if peer.announce.owed
                && !peer.announce.inflight
                && let Some(next) = peer.announce.next
            {
                earlier(&mut soonest, next);
            }
            if peer.pull.owed && !peer.pull.inflight {
                match peer.asked {
                    Some(asked) => earlier(&mut soonest, asked + PAGE_WAIT),
                    None => {
                        if let Some(next) = peer.pull.next {
                            earlier(&mut soonest, next);
                        }
                    }
                }
            }
        }
        soonest.map(|at| at.saturating_duration_since(now))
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
            let members: Vec<PeerId> = projection
                .members()
                .iter()
                .filter(|member| member.state == MemberState::Current && member.peer != me)
                .map(|member| member.peer.clone())
                .collect();
            Ok((current, members, store.head_refs(), projection.version()))
        });
        let Ok((current, members, refs, version)) = read else {
            return;
        };
        let due = {
            let mut state = self.state.lock();
            let held = state.rooms.entry(*room).or_default();
            held.version = version;
            if current {
                held.peers.retain(|peer, _| members.contains(peer));
                for member in &members {
                    held.peers.entry(member.clone()).or_default();
                }
            } else {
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
                } = held;
                // A pull whose page never came (lost, dropped or replaced on its way) is asked
                // again after the member's backoff: the wait is a failure like any other.
                for duties in peers.values_mut() {
                    let lost = duties
                        .asked
                        .is_some_and(|asked| now.saturating_duration_since(asked) >= PAGE_WAIT);
                    if lost && !duties.pull.inflight {
                        duties.asked = None;
                        duties.pull.failed(now);
                    }
                }
                // One catch-up at a time per room: the pages of two members would carry the
                // same entries twice.
                let mut pulling = peers.values().any(|duties| {
                    duties.pull.inflight
                        || duties
                            .asked
                            .is_some_and(|asked| now.saturating_duration_since(asked) < PAGE_WAIT)
                });
                for (peer, duties) in peers.iter_mut() {
                    if statement.is_some() && duties.announce.due(now) {
                        duties.announce.owed = false;
                        duties.announce.inflight = true;
                        jobs.push(Job::Announce(*room, peer.clone(), *version));
                    }
                    if !pulling && duties.pull.due(now) {
                        pulling = true;
                        duties.pull.inflight = true;
                        duties.asked = None;
                        jobs.push(Job::Pull(*room, peer.clone(), *version));
                    }
                }
            }
        }
        for job in jobs {
            let this = Arc::clone(self);
            self.tasks.spawn(async move {
                match job {
                    Job::Announce(room, peer, version) => this.announce(room, peer, version).await,
                    Job::Pull(room, peer, version) => this.pull(room, peer, version).await,
                }
                this.nudge();
            });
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
            // A member that answered, even to refuse, has said what it will do: it has rooms
            // off, speaks another version, or does not count this host a member. Asking again
            // changes none of that, and it asks for this host's statement when it needs it.
            // Only a send that got no answer is owed again.
            Some(bytes) => self
                .link
                .announce_heads(room, version, &peer, bytes)
                .await
                .is_ok(),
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
            }
        }
    }

    async fn pull(self: &Arc<Self>, room: RoomId, peer: PeerId, version: u16) {
        let theirs = self
            .state
            .lock()
            .rooms
            .get(&room)
            .and_then(|held| held.peers.get(&peer))
            .and_then(|duties| duties.theirs.clone());
        let plan = self
            .blocking(move |this| {
                this.host
                    .read_room(&room, |store| store.pull_for(theirs.as_ref()))
                    .ok()
                    .flatten()
            })
            .await
            .flatten();
        let Some(pull) = plan else {
            self.settle_pull(&room, &peer, |duties| {
                duties.pull.owed = false;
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
        let now = self.link.clock().now();
        self.settle_pull(&room, &peer, |duties| match sent {
            Ok(RoomReply::Accepted) => {
                // Taken, not answered: the backoff resets when the page comes.
                duties.pull.next = None;
                duties.asked = Some(now);
                duties.unreachable = false;
            }
            // The member says it will not serve this host: asking again does not change that.
            Ok(RoomReply::Refused(_)) => {
                duties.pull.owed = false;
                duties.unreachable = false;
            }
            Err(_) => {
                duties.pull.failed(now);
                duties.unreachable = true;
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
            if store.knows(heads.attester()) {
                store.record_heads(heads.clone())?;
            }
            Ok((store.pull_for(Some(&heads)).is_some(), store.behind(&heads)))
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
        // Only a statement that says more than the last resets the backoff of a pull: a
        // member cannot speed up its own retries by repeating itself.
        let news = duties
            .theirs
            .as_ref()
            .is_none_or(|held| heads.replaces(held));
        if lacking {
            duties.pull.owed = true;
            if news {
                duties.pull.next = None;
                duties.rounds = 0;
            }
        }
        if behind && heads.attester() == from {
            duties.announce.owed = true;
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
            .and_then(|duties| duties.asked.take().map(|_| duties.theirs.clone()));
        let Some(theirs) = ticket else {
            return RoomReply::Refused(LinkRefusal::NotAuthorized);
        };
        let host = Arc::clone(&self.host);
        let (stored, behind) = tokio::task::spawn_blocking(move || {
            let stored = ingest_all(&host, room, &entries);
            let behind = host
                .read_room(&room, |store| store.pull_for(theirs.as_ref()).is_some())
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
                    duties.pull.owed = behind && duties.rounds < MAX_ROUNDS;
                    duties.pull.succeeded();
                } else if behind {
                    // A page that moved nothing while this host is still behind what the member
                    // says it holds is a failed pull: it is asked again on the backoff, and
                    // another member is still a source meanwhile. A quiet member sends no
                    // further statement, so the gap must not be forgotten.
                    duties.pull.failed(now);
                } else {
                    duties.pull.owed = false;
                    duties.pull.succeeded();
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

/// The rooms in this host's data directory. A directory that is no room's name is skipped.
fn stored_rooms(host: &RoomHost) -> Vec<RoomId> {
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

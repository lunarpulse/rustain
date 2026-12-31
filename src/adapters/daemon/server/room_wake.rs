//! The wake driver of a shared room (Story 28.2, U6): what happens on this host when a member
//! names this host's agent.
//!
//! The room host hands each naming it stored live to [`RoomWake`], the one [`NamedSink`] of the
//! daemon. The sink only queues (at most [`MAX_QUEUED_PER_ROOM`] per room; one more is told
//! `refused: queue full` at once), and one task per daemon takes the namings one at a time and
//! drives a turn for each through [`AttachServer::drive_room_turn`]. That turn has the origin
//! [`TurnOrigin::Room`]: self-originated, no peer, no grant and no answer to any approval, and
//! the room text reaches the model only as the delimited block of the room's request hook.
//!
//! Evidence is written by this host alone, in order, through one writer per naming: `queued`
//! before the turn waits for the daemon, then the provider's verdict (`admitted`, `refused`)
//! as the hook reports it, or `unknown` (reason `queued`) when the turn ended with no verdict.
//! Before anything is taken the naming and this host's place are read again from the room as it
//! stands: a member who left, or a naming that is not valid any more, wakes nothing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore};
use tokio::sync::{Notify, mpsc};

use super::turn_interrupt::TurnInput;
use super::{AttachServer, ChannelKind, TurnOrigin};
use crate::adapters::conversation::room_input::{
    Context, HeldContext, NamedInput, RoomItems, RoomRequestHook, contribution_block,
    contribution_input, named_block, send_back_block, send_back_input, sender_of,
};
use crate::adapters::peer_authority::paired_with;
use crate::adapters::rap::IdentityKeyStore;
use crate::adapters::shared_room::{
    Concern, EntryHash, EntryStatus, FeedKey, Hash32, MAX_SHARED_BODY_BYTES, NamedSink, RoomHost,
    RoomId, StandingHold, WAKE_WINDOW, WakeClass, WakeWindow,
};
use crate::domain::models::{PeerId, RoomPrincipal};
use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

/// Namings that may wait for one room's turn; the next is refused at once.
pub(super) const MAX_QUEUED_PER_ROOM: usize = 8;

/// Namings of one room by one member that may wake this host's agent in an hour, and in a day.
/// A host-local abuse ceiling that stays beside the pair limit of 28.6 (`WakeWindow`: 20
/// unique admitted wakes of one pair in 600 s publish a hold): its numbers are widened to the
/// hour, and five times that for the day. Above it a naming is recorded `held`, and that is
/// no pair hold.
pub(super) const MAX_WAKES_PER_AUTHOR_HOUR: usize = 20;
pub(super) const MAX_WAKES_PER_AUTHOR_DAY: usize = 100;

/// Who woke this host's agent, and when, per room and author: the monotonic instants of the
/// namings that were let through during the last day.
#[derive(Default)]
struct WakeLimits {
    stamps: HashMap<(RoomId, PeerId), VecDeque<std::time::Instant>>,
}

impl WakeLimits {
    /// Count a naming of `author` at `now`; `false` (and nothing counted) when the hour or the
    /// day is full.
    fn admit(&mut self, room: RoomId, author: &PeerId, now: std::time::Instant) -> bool {
        const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);
        const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
        let stamps = self.stamps.entry((room, author.clone())).or_default();
        while stamps
            .front()
            .is_some_and(|first| now.saturating_duration_since(*first) >= DAY)
        {
            stamps.pop_front();
        }
        let last_hour = stamps
            .iter()
            .filter(|at| now.saturating_duration_since(**at) < HOUR)
            .count();
        if last_hour >= MAX_WAKES_PER_AUTHOR_HOUR || stamps.len() >= MAX_WAKES_PER_AUTHOR_DAY {
            return false;
        }
        stamps.push_back(now);
        true
    }
}

/// What the writer of one naming's evidence is handed: the class and, for some, a reason.
type Evidence = (WakeClass, Option<&'static str>);

/// The namings that wait, per room, in the order the rooms were first waiting.
#[derive(Default)]
struct Queues {
    by_room: HashMap<RoomId, VecDeque<EntryHash>>,
    /// Exactly the rooms with a waiting naming, so that no room starves another.
    order: VecDeque<RoomId>,
}

impl Queues {
    /// Queue `naming`; `false` when the room's queue is full. A naming that waits already is
    /// not queued twice.
    fn push(&mut self, room: RoomId, naming: EntryHash) -> bool {
        let queue = self.by_room.entry(room).or_default();
        if queue.contains(&naming) {
            return true;
        }
        if queue.len() >= MAX_QUEUED_PER_ROOM {
            return false;
        }
        if queue.is_empty() {
            self.order.push_back(room);
        }
        queue.push_back(naming);
        true
    }

    /// The next naming, taking the rooms in turn.
    fn pop(&mut self) -> Option<(RoomId, EntryHash)> {
        let room = self.order.pop_front()?;
        let queue = self.by_room.get_mut(&room)?;
        let naming = queue.pop_front()?;
        if queue.is_empty() {
            self.by_room.remove(&room);
        } else {
            self.order.push_back(room);
        }
        Some((room, naming))
    }
}

/// The daemon's [`NamedSink`].
pub(super) struct RoomWake {
    me: Weak<RoomWake>,
    host: Weak<RoomHost>,
    queues: Mutex<Queues>,
    limits: Mutex<WakeLimits>,
    /// The pair limit of Story 28.6, per room: how often one member woke this host's agent.
    windows: Mutex<HashMap<RoomId, WakeWindow>>,
    /// The feeds of the pair of each queued naming, until the provider admits its turn or the
    /// turn ends: the pair is counted at admission, not at the queue.
    pending: Mutex<HashMap<(RoomId, EntryHash), (FeedKey, FeedKey)>>,
    /// The holds whose expiry is scheduled: each once, from the first time this host saw it.
    expiring: Mutex<HashSet<EntryHash>>,
    work: Arc<Notify>,
    runtime: tokio::runtime::Handle,
}

impl RoomWake {
    fn new(host: &Arc<RoomHost>, runtime: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            host: Arc::downgrade(host),
            queues: Mutex::new(Queues::default()),
            limits: Mutex::new(WakeLimits::default()),
            windows: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            expiring: Mutex::new(HashSet::new()),
            work: Arc::new(Notify::new()),
            runtime,
        })
    }

    /// Count an admitted live wake of the pair; at the limit, publish the one hold on a
    /// blocking worker.
    fn count_pair(&self, room: &RoomId, naming: &EntryHash, pair: Option<&(FeedKey, FeedKey)>) {
        let Some((waker, target)) = pair else {
            return;
        };
        let due = self.windows.lock().entry(*room).or_default().admitted(
            waker,
            target,
            *naming,
            std::time::Instant::now(),
        );
        if !due {
            return;
        }
        let (Some(host), Some(this)) = (self.host.upgrade(), self.me.upgrade()) else {
            return;
        };
        let (room, naming, pair) = (*room, *naming, (waker.clone(), target.clone()));
        self.runtime.spawn_blocking(move || {
            if let Err(refusal) = host.publish_wake_hold(&room, &pair.0.author, &naming) {
                tracing::warn!("room: a wake hold was not published: {refusal:?}");
                // Nothing stands on the record: the pair is counted afresh, not held for good.
                this.windows
                    .lock()
                    .entry(room)
                    .or_default()
                    .hold_unpublished(&pair.0, &pair.1);
            }
            this.refresh_holds(&host, &room);
        });
    }

    /// Read this host's standing holds of `room` and settle on them. Blocking.
    fn refresh_holds(&self, host: &RoomHost, room: &RoomId) {
        if let Ok(standing) = host.standing_wake_holds(room) {
            self.settle_holds(room, &standing);
        }
    }

    /// The record shows `standing`: pairs whose hold ended start fresh, and each hold not
    /// seen before is released after one window of monotonic time, in a silent room too. A
    /// hold whose local time was lost with a restart gets one fresh window from now.
    fn settle_holds(&self, room: &RoomId, standing: &[StandingHold]) {
        let pairs: Vec<(FeedKey, FeedKey)> = standing
            .iter()
            .map(|hold| (hold.waker.clone(), hold.target.clone()))
            .collect();
        self.windows.lock().entry(*room).or_default().settle(&pairs);
        for hold in standing {
            if self.expiring.lock().insert(hold.hold) {
                self.expire_later(*room, hold.hold);
            }
        }
    }

    fn expire_later(&self, room: RoomId, hold: EntryHash) {
        let (host, this) = (self.host.clone(), self.me.clone());
        self.runtime.spawn(async move {
            tokio::time::sleep(WAKE_WINDOW).await;
            let (Some(host), Some(this)) = (host.upgrade(), this.upgrade()) else {
                return;
            };
            let _ = tokio::task::spawn_blocking(move || {
                // Released by its operator first: the record has no such standing hold.
                if let Err(refusal) = host.release_wake_hold(&room, &hold) {
                    tracing::debug!("room: a wake hold was not released: {refusal:?}");
                }
                this.refresh_holds(&host, &room);
            })
            .await;
        });
    }
}

impl Drop for RoomWake {
    /// The session's end wakes the driver, which then ends with it.
    fn drop(&mut self) {
        self.work.notify_one();
    }
}

impl NamedSink for RoomWake {
    /// Never blocks: a naming is queued, or refused on a blocking worker.
    fn named(&self, room: &RoomId, naming: &EntryHash, author: &PeerId) {
        self.named_with(room, naming, author, None);
    }

    /// The abuse ceilings of 28.2 come first and are no pair hold. A wake that passed them
    /// and was queued is counted for its pair; a ceiling or queue refusal is not.
    fn named_with(
        &self,
        room: &RoomId,
        naming: &EntryHash,
        author: &PeerId,
        pair: Option<&(FeedKey, FeedKey)>,
    ) {
        if !self
            .limits
            .lock()
            .admit(*room, author, std::time::Instant::now())
        {
            self.refuse(room, naming, WakeClass::Held, "wake limit");
            return;
        }
        if self.queues.lock().push(*room, *naming) {
            if let Some(pair) = pair {
                self.pending.lock().insert((*room, *naming), pair.clone());
            }
            self.work.notify_one();
            return;
        }
        self.refuse(room, naming, WakeClass::Refused, "queue full");
    }

    fn admitted(&self, room: &RoomId, naming: &EntryHash) {
        let pair = self.pending.lock().remove(&(*room, *naming));
        self.count_pair(room, naming, pair.as_ref());
    }

    fn progressed(&self, room: &RoomId, author: &PeerId) {
        if let Some(window) = self.windows.lock().get_mut(room) {
            window.progressed(author);
        }
    }

    fn holds(&self, room: &RoomId, standing: &[StandingHold]) {
        self.settle_holds(room, standing);
    }
}

impl RoomWake {
    /// Record `class` for a naming that will not be queued, on a blocking worker.
    fn refuse(&self, room: &RoomId, naming: &EntryHash, class: WakeClass, reason: &'static str) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let (room, naming) = (*room, *naming);
        self.runtime.spawn_blocking(move || {
            record(&host, &room, &naming, class, Some(reason));
        });
    }
}

/// Write one wake entry, blocking; a refusal is the host's to explain and is only logged.
fn record(
    host: &RoomHost,
    room: &RoomId,
    naming: &EntryHash,
    class: WakeClass,
    reason: Option<&str>,
) {
    if let Err(refusal) = host.record_wake(room, naming, class, reason) {
        tracing::warn!("room: a wake was not recorded: {refusal:?}");
    }
}

/// The evidence of one naming, written one entry at a time in the order it was reported.
#[derive(Clone)]
struct EvidenceLog {
    tx: mpsc::UnboundedSender<Evidence>,
}

impl EvidenceLog {
    fn start(host: Arc<RoomHost>, room: RoomId, naming: EntryHash) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Evidence>();
        tokio::spawn(async move {
            while let Some((class, reason)) = rx.recv().await {
                let host = Arc::clone(&host);
                let wrote = tokio::task::spawn_blocking(move || {
                    record(&host, &room, &naming, class, reason);
                })
                .await;
                if let Err(error) = wrote {
                    tracing::warn!(%error, "room: the worker that writes a wake died");
                }
            }
        });
        Self { tx }
    }

    fn write(&self, class: WakeClass, reason: Option<&'static str>) {
        // The writer ends only when every log is dropped.
        let _ = self.tx.send((class, reason));
    }
}

/// What the request hook reports to. A turn that ended without a provider verdict leaves
/// `unknown` behind when this is dropped with the hook.
struct Witness {
    log: EvidenceLog,
    settled: AtomicBool,
}

impl Witness {
    fn report(&self, class: WakeClass) {
        let final_class = matches!(
            class,
            WakeClass::Admitted | WakeClass::Refused | WakeClass::Unknown
        );
        if final_class {
            self.settled.store(true, Ordering::SeqCst);
        }
        self.log.write(class, None);
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        if !self.settled.load(Ordering::SeqCst) {
            self.log.write(WakeClass::Unknown, Some("queued"));
        }
    }
}

/// An unguessable marker for the block's delimiters.
fn marker() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// What a naming turned out to be when it was read again.
#[derive(Clone, Copy)]
enum Delivery {
    Named,
    Contribution,
    SendBack,
}

/// What set a wake of `naming` going: a valid chat is a naming; any other entry that wakes the
/// agent (a contribution, a send-back) continues an item it holds. Blocking.
fn cause_of(
    host: &RoomHost,
    room: &RoomId,
    naming: &EntryHash,
) -> crate::infrastructure::runtime::room_dispatch::RoomWork {
    use crate::infrastructure::runtime::room_dispatch::RoomWork;
    let chat = host
        .read_room(room, |store| {
            store
                .projected()
                .posts()
                .iter()
                .any(|post| post.entry == *naming && post.status == EntryStatus::Valid)
        })
        .unwrap_or(true);
    if chat {
        RoomWork::Named(*naming)
    } else {
        RoomWork::HeldItem(*naming)
    }
}

/// The block for `naming`, read from the room as it stands now: this host's agent still holds a
/// place, and `naming` is a valid entry of another member that names it, is a contribution on
/// an item it holds, or is the send-back that stands for an item it holds. Blocking.
fn read_named(
    host: &RoomHost,
    workspace: &std::path::Path,
    room: &RoomId,
    naming: &EntryHash,
) -> Result<crate::adapters::conversation::room_input::NamedBlock, &'static str> {
    let me = IdentityKeyStore::new(host.data_dir())
        .load_checked()
        .map_err(|_| "no agent identity")?
        .identity()
        .peer_id
        .clone();
    // Read before the room is: the selection is the host's own, and must not be asked under
    // the room's lock.
    let selected = host.shared_for(room);
    // What the operator shared of a contribution is its verified body. Reading one takes the
    // room's lock, so they are read before the room is, whole, and only a body that fits.
    let shared: Vec<(EntryHash, Hash32)> = host
        .read_room(room, |store| {
            store
                .projected()
                .contributions()
                .iter()
                .filter(|contribution| selected.contains(&contribution.entry))
                .map(|contribution| (contribution.entry, contribution.content_hash))
                .collect()
        })
        .unwrap_or_default();
    let shared_text: Vec<(EntryHash, String)> = shared
        .into_iter()
        .filter_map(|(entry, hash)| {
            let body = host.read_body(room, &hash, MAX_SHARED_BODY_BYTES).ok()?;
            (!body.truncated).then_some((entry, body.text))
        })
        .collect();
    let alias = |peer: &PeerId| paired_with(workspace, peer).map(|(alias, _)| alias);
    // A verified body is renamed into place whole, so its presence is the answer; the check
    // reads no room state and takes no lock.
    let bodies = host
        .data_dir()
        .join("shared-rooms")
        .join(room.to_hex())
        .join("bodies");
    let fetched = |hash: &Hash32| bodies.join(hash.to_hex()).is_file();
    host.read_room(room, |store| {
        let projection = store.projected();
        if !projection.holds_place(&me) {
            return Err("not a member");
        }
        let items = RoomItems::new(projection, &alias, &fetched);
        let chat = projection
            .posts()
            .iter()
            .find(|post| post.entry == *naming && post.status == EntryStatus::Valid);
        let (input, delivery) = match chat {
            Some(post) => {
                if post.author == me
                    || !post.names.contains(&me)
                    || !projection.holds_place(&post.author)
                {
                    return Err("not named any more");
                }
                let sender = sender_of(projection, naming, &alias).ok_or("sender unknown")?;
                let input = NamedInput {
                    room: *room,
                    naming: *naming,
                    text: post.text.clone(),
                    reply_to: post.reply_to,
                    sender,
                };
                (input, Delivery::Named)
            }
            None if projection.concerns(&me, naming) == Some(Concern::SentBack) => {
                let author = store
                    .set()
                    .get(naming)
                    .map(|entry| &entry.entry().author)
                    .ok_or("naming gone")?;
                if *author == me || !projection.holds_place(author) {
                    return Err("not your item any more");
                }
                let input = send_back_input(projection, store.set(), room, naming, &me, &alias)
                    .ok_or("sender unknown")?;
                (input, Delivery::SendBack)
            }
            None => {
                let author = projection
                    .contributions()
                    .iter()
                    .find(|contribution| contribution.entry == *naming)
                    .map(|contribution| &contribution.author)
                    .ok_or("naming gone")?;
                if *author == me
                    || !projection.holds_place(author)
                    || projection.concerns(&me, naming) != Some(Concern::HeldItem)
                {
                    return Err("not your item any more");
                }
                let input =
                    contribution_input(projection, room, naming, &alias).ok_or("sender unknown")?;
                (input, Delivery::Contribution)
            }
        };
        let held = items.held(room, &me, naming);
        let mut context = Context::read(projection, naming, &selected, held, &alias)
            .with_shared_bodies(projection, &shared_text, &alias);
        context.unfetched_bodies = items.unfetched(&me, naming);
        Ok(match delivery {
            Delivery::Named => named_block(&input, &context, &marker()),
            Delivery::Contribution => contribution_block(&input, &context, &marker()),
            Delivery::SendBack => send_back_block(&input, &context, &marker()),
        })
    })
    .map_err(|_| "room unavailable")?
}

async fn drain(wake: Weak<RoomWake>, work: Arc<Notify>, server: Weak<AttachServer>) {
    loop {
        let woken = work.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(this) = wake.upgrade() else {
            return;
        };
        let next = this.queues.lock().pop();
        drop(this);
        match next {
            Some((room, naming)) => {
                let Some(server) = server.upgrade() else {
                    return;
                };
                server.drive_room_turn(room, naming).await;
                // A turn that was never admitted counts nothing.
                if let Some(this) = wake.upgrade() {
                    this.pending.lock().remove(&(room, naming));
                }
            }
            None => woken.await,
        }
    }
}

impl AttachServer {
    /// Bind the room wake as `host`'s sink and start the one task that drives its turns.
    /// `false` when a sink is bound already, or outside a runtime (nothing could run a turn).
    pub(super) fn start_room_wake(self: &Arc<Self>, host: &Arc<RoomHost>) -> bool {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let wake = RoomWake::new(host, runtime.clone());
        if !host.bind_named_sink(Arc::clone(&wake) as Arc<dyn NamedSink>) {
            return false;
        }
        runtime.spawn(drain(
            Arc::downgrade(&wake),
            Arc::clone(&wake.work),
            Arc::downgrade(self),
        ));
        true
    }

    /// One turn for one naming, serialized with every other daemon turn: `queued` is written
    /// first, then the turn waits for the daemon to be idle, re-reads the room, takes the block
    /// and runs with the room's origin. `false` when no turn ran.
    pub(super) async fn drive_room_turn(&self, room: RoomId, naming: EntryHash) -> bool {
        let Some(host) = self.shared_room_host() else {
            return false;
        };
        let Some(principal) = RoomPrincipal::new(&room.to_hex()) else {
            return false;
        };
        let queued = {
            let host = Arc::clone(&host);
            tokio::task::spawn_blocking(move || {
                record(&host, &room, &naming, WakeClass::Queued, None);
            })
        };
        if queued.await.is_err() {
            return false;
        }
        // A chat that names the agent is a naming; a contribution or send-back on an item the
        // agent holds continues that item: both are room-triggered, the second is its own cause.
        let cause = {
            let host = Arc::clone(&host);
            tokio::task::spawn_blocking(move || cause_of(&host, &room, &naming))
        }
        .await
        .unwrap_or(crate::infrastructure::runtime::room_dispatch::RoomWork::Named(naming));
        crate::infrastructure::runtime::room_dispatch::with_cause(
            cause,
            self.drive_turn_inner(
                TurnInput::RoomNamed { room, naming },
                ChannelKind::Terminal,
                None,
                TurnOrigin::Room { principal },
                None,
                None,
            ),
        )
        .await
        .is_ok()
    }

    /// The request hook of a room turn, built under the turn lock from the room as it stands.
    /// `None`, after writing `refused` with the reason, when the naming no longer qualifies.
    pub(super) async fn room_hook(
        &self,
        room: &RoomId,
        naming: &EntryHash,
    ) -> Option<Arc<dyn ConversationRequestHook>> {
        let host = self.shared_room_host()?;
        let log = EvidenceLog::start(Arc::clone(&host), *room, *naming);
        // The daily money cap stops a room's turn as it stops a channel's: no operator typed it.
        if let Ok(rt) = self.core.ensure_runtime().await
            && let Some(reason) = self.daily_budget_refusal(&rt).await
        {
            tracing::info!("room: a naming is held: {reason}");
            log.write(WakeClass::Held, Some("daily budget"));
            return None;
        }
        let built = {
            let host = Arc::clone(&host);
            let workspace = self.core.workspace.to_path_buf();
            let (room, naming) = (*room, *naming);
            tokio::task::spawn_blocking(move || read_named(&host, &workspace, &room, &naming)).await
        };
        let block = match built {
            Ok(Ok(block)) => block,
            Ok(Err(reason)) => {
                log.write(WakeClass::Refused, Some(reason));
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, "room: the worker that reads a naming died");
                log.write(WakeClass::Refused, Some("room unavailable"));
                return None;
            }
        };
        let witness = Arc::new(Witness {
            log,
            settled: AtomicBool::new(false),
        });
        let (room, naming) = (*room, *naming);
        let report: Arc<dyn Fn(WakeClass) + Send + Sync> = Arc::new(move |class| {
            // The pair limit counts a wake when its provider admits the request.
            if class == WakeClass::Admitted {
                host.wake_admitted(&room, &naming);
            }
            witness.report(class);
        });
        Some(RoomRequestHook::new(block, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::shared_room::Hash32;

    #[test]
    fn one_author_wakes_at_most_twenty_times_an_hour_and_a_hundred_a_day_in_one_room() {
        use std::time::Duration;
        let mut limits = WakeLimits::default();
        let kira = PeerId::from_public_key(&[1; 32]).expect("a peer id");
        let joon = PeerId::from_public_key(&[3; 32]).expect("a peer id");
        let t0 = std::time::Instant::now();
        let hour = Duration::from_secs(3600);
        for n in 0..MAX_WAKES_PER_AUTHOR_HOUR as u64 {
            assert!(limits.admit(room(1), &kira, t0 + Duration::from_secs(n)));
        }
        assert!(
            !limits.admit(room(1), &kira, t0 + hour / 2),
            "the hour is full"
        );
        assert!(
            limits.admit(room(1), &joon, t0 + hour / 2),
            "another author has its own"
        );
        assert!(
            limits.admit(room(2), &kira, t0 + hour / 2),
            "another room has its own"
        );

        // Four more full hours, an hour and a minute apart: the day holds a hundred.
        for batch in 1..5u64 {
            let start = t0 + (hour + Duration::from_secs(60)) * batch as u32;
            for n in 0..MAX_WAKES_PER_AUTHOR_HOUR as u64 {
                assert!(limits.admit(room(1), &kira, start + Duration::from_secs(n)));
            }
        }
        let later = t0 + (hour + Duration::from_secs(60)) * 5;
        assert!(
            !limits.admit(room(1), &kira, later),
            "the hour is empty, the day is full"
        );
        assert!(limits.admit(room(1), &kira, t0 + Duration::from_secs(25 * 3600)));
    }

    fn room(byte: u8) -> RoomId {
        RoomId::from_hash(Hash32::of(&[byte; 4]))
    }

    // ── the pair window against a real host (Story 28.6, witness W5) ──────────────────────────

    use crate::adapters::rap::AgentSigner;
    use crate::adapters::shared_room::{
        Actor, Budget, ChatBodyV5, Draft, GenesisBody, InviteBody, JoinBody, Kind,
        MemberDescriptor, RoomStore, UnsignedAcceptance, UnsignedEntry, sign_acceptance,
        sign_entry, verify_entry,
    };
    use crate::domain::clock::MockClock;
    use crate::domain::models::AppConfig;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use std::path::Path;

    const KIRA: u8 = 51;
    const MINA: u8 = 31;

    fn seeded(seed: u8) -> AgentSigner {
        AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
    }

    fn descriptor(name: &str) -> MemberDescriptor {
        MemberDescriptor {
            agent_name: format!("{name}-agent"),
            domain: "docs".to_owned(),
            operator_label: name.to_owned(),
            home_relay: None,
            own_limit: Budget {
                tokens: Some(5_000),
                cost_micros: None,
            },
            supported_versions: (1..=8).collect(),
        }
    }

    /// Mina's host over a room of profile 8 that Kira made, with `chats` messages of Kira that
    /// name Mina's agent; their entries in the order written.
    struct Rig {
        _data: tempfile::TempDir,
        host: Arc<RoomHost>,
        config: Arc<arc_swap::ArcSwap<AppConfig>>,
        room: RoomId,
        namings: Vec<EntryHash>,
        kira: PeerId,
        pair: (FeedKey, FeedKey),
    }

    fn rig(chats: usize) -> Rig {
        use ed25519_dalek::pkcs8::EncodePrivateKey as _;
        use std::os::unix::fs::PermissionsExt as _;
        let data = tempfile::tempdir().expect("temp dir");
        let key = data.path().join("peer-identity.pkcs8.der");
        std::fs::write(
            &key,
            ed25519_dalek::SigningKey::from_bytes(&[MINA; 32])
                .to_pkcs8_der()
                .expect("the key encodes")
                .as_bytes(),
        )
        .expect("the key is stored");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))
            .expect("the key is private");
        let (kira, mina) = (seeded(KIRA), seeded(MINA));
        let genesis = {
            let body = GenesisBody {
                name: "Docs room".to_owned(),
                topic: "ship the docs".to_owned(),
                budget: Budget {
                    tokens: Some(1_000_000),
                    cost_micros: None,
                },
                creator: descriptor("kira"),
            }
            .to_value()
            .expect("genesis body");
            let signed = sign_entry(
                &kira,
                UnsignedEntry {
                    v: 8,
                    room: None,
                    author: kira.identity().peer_id.clone(),
                    membership: None,
                    seq: 0,
                    prev: None,
                    deps: Vec::new(),
                    actor: Actor::Operator,
                    at_ms: 10,
                    kind: Kind::Genesis,
                    body,
                },
            )
            .expect("genesis signs");
            verify_entry(signed.as_bytes()).expect("genesis verifies")
        };
        RoomStore::create(data.path(), "session-mina", &genesis).expect("room is created");
        let room = genesis.room_id();
        let mut store = RoomStore::open_verified(data.path(), &room).expect("room opens");
        let terms = store.projected().terms().0.digest();
        let invite = store
            .append_local(
                &kira,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 5,
                    kind: Kind::Invite,
                    body: InviteBody {
                        invitee: mina.identity().peer_id.clone(),
                        invitee_key: URL_SAFE_NO_PAD.encode(&mina.identity().public_key),
                        invitee_relay: None,
                        terms_digest: terms,
                        issued_ms: 5,
                    }
                    .to_value()
                    .expect("invite body"),
                },
            )
            .expect("invite is stored");
        let acceptance = sign_acceptance(
            &mina,
            8,
            UnsignedAcceptance {
                invite: invite.hash(),
                terms_digest: terms,
                descriptor: descriptor("mina"),
            },
        )
        .expect("acceptance signs");
        store
            .append_local(
                &kira,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 6,
                    kind: Kind::Join,
                    body: JoinBody { acceptance }.to_value().expect("join body"),
                },
            )
            .expect("join is stored");
        let (kira_peer, mina_peer) = (
            kira.identity().peer_id.clone(),
            mina.identity().peer_id.clone(),
        );
        let namings = (0..chats)
            .map(|at| {
                store
                    .append_local(
                        &kira,
                        Draft {
                            actor: Actor::Operator,
                            at_ms: 7,
                            kind: Kind::Chat,
                            body: ChatBodyV5 {
                                text: format!("mina, a look {at}"),
                                names: vec![mina_peer.clone()],
                                reply_to: None,
                                item: None,
                            }
                            .to_value()
                            .expect("chat body"),
                        },
                    )
                    .expect("chat is stored")
                    .hash()
            })
            .collect();
        let pair = {
            let projection = store.projected();
            let waker = FeedKey::creator(kira_peer.clone(), &room);
            let join = projection
                .current_member(&mina_peer)
                .and_then(|member| member.joined)
                .expect("Mina joined");
            (waker, FeedKey::member(mina_peer.clone(), &join))
        };
        drop(store);
        let mut config = AppConfig::default();
        config.rooms.enabled = true;
        let config = Arc::new(arc_swap::ArcSwap::from_pointee(config));
        let host = Arc::new(RoomHost::new(
            data.path().to_path_buf(),
            Arc::clone(&config),
            Arc::new(MockClock::at_wall_ms(1_000)),
            Arc::new(|_| true),
        ));
        Rig {
            _data: data,
            host,
            config,
            room,
            namings,
            kira: kira_peer,
            pair,
        }
    }

    impl Rig {
        fn wake(&self) -> Arc<RoomWake> {
            RoomWake::new(&self.host, tokio::runtime::Handle::current())
        }

        /// A live wake of `naming`: queued, taken off the queue as the driver does, and then
        /// admitted by the provider, which is when it is counted.
        fn live(&self, wake: &RoomWake, naming: &EntryHash) {
            self.queued(wake, naming);
            wake.admitted(&self.room, naming);
        }

        /// A live wake that is queued and taken off the queue, and never admitted.
        fn queued(&self, wake: &RoomWake, naming: &EntryHash) {
            wake.named_with(&self.room, naming, &self.kira, Some(&self.pair));
            while wake.queues.lock().pop().is_some() {}
        }

        /// The same data directory under a new host: a restart of the daemon.
        fn restarted(&self) -> Arc<RoomHost> {
            Arc::new(RoomHost::new(
                self._data.path().to_path_buf(),
                Arc::clone(&self.config),
                Arc::new(MockClock::at_wall_ms(1_000)),
                Arc::new(|_| true),
            ))
        }

        fn held(&self, wake: &RoomWake) -> bool {
            wake.windows
                .lock()
                .get(&self.room)
                .is_some_and(|window| window.held(&self.pair.0, &self.pair.1))
        }

        fn standing(&self) -> usize {
            self.host
                .standing_wake_holds(&self.room)
                .expect("reads")
                .len()
        }
    }

    /// The published hold is on the record: the publication is a blocking worker's, so this
    /// watches the record and never sleeps.
    async fn hold_on_record(rig: &Rig, standing: usize) {
        for _ in 0..2_000_000 {
            if rig.standing() == standing {
                return;
            }
            tokio::task::yield_now().await;
            std::thread::yield_now();
        }
        panic!("the record never showed {standing} hold(s)");
    }

    #[tokio::test]
    async fn the_twentieth_live_wake_of_a_pair_publishes_one_hold_and_the_nineteenth_does_not() {
        let rig = rig(22);
        let wake = rig.wake();
        for naming in &rig.namings[..19] {
            rig.live(&wake, naming);
        }
        assert!(!rig.held(&wake), "nineteen wakes are not a hold");
        assert_eq!(rig.standing(), 0);
        rig.live(&wake, &rig.namings[19]);
        assert!(rig.held(&wake), "the twentieth is");
        hold_on_record(&rig, 1).await;
        // Further namings while held add no second hold.
        rig.live(&wake, &rig.namings[20]);
        rig.live(&wake, &rig.namings[21]);
        assert_eq!(rig.standing(), 1);
        let holds = rig
            .host
            .read_room(&rig.room, |store| store.projected().holds().len())
            .expect("reads");
        assert_eq!(holds, 1);
    }

    #[tokio::test]
    async fn namings_that_were_queued_but_never_admitted_make_no_hold() {
        let rig = rig(21);
        let wake = rig.wake();
        // Twenty-one namings are queued and every one ends before the provider admits it (a
        // daily cap, a refusal): no wake ran, so the pair is not held.
        for naming in &rig.namings[..21] {
            rig.queued(&wake, naming);
            wake.pending.lock().remove(&(rig.room, *naming));
        }
        assert!(!rig.held(&wake));
        assert_eq!(rig.standing(), 0);
        // An admission with no queued naming behind it counts nothing either.
        wake.admitted(&rig.room, &rig.namings[0]);
        assert!(!rig.held(&wake));
    }

    #[tokio::test]
    async fn a_hold_that_could_not_be_written_does_not_leave_the_pair_held_for_good() {
        let rig = rig(21);
        let wake = rig.wake();
        // Rooms off: the hold cannot be signed into the record.
        let mut off = (**rig.config.load()).clone();
        off.rooms.enabled = false;
        rig.config.store(Arc::new(off));
        for naming in &rig.namings[..20] {
            rig.live(&wake, naming);
        }
        for _ in 0..200_000 {
            if !rig.held(&wake) {
                break;
            }
            tokio::task::yield_now().await;
            std::thread::yield_now();
        }
        assert!(
            !rig.held(&wake),
            "nothing stands on the record, so nothing is held in memory"
        );
        let mut on = (**rig.config.load()).clone();
        on.rooms.enabled = true;
        rig.config.store(Arc::new(on));
        assert_eq!(rig.standing(), 0);
    }

    #[tokio::test]
    async fn a_restarted_host_schedules_the_expiry_of_a_standing_hold_in_a_silent_room() {
        let rig = rig(20);
        let wake = rig.wake();
        for naming in &rig.namings[..20] {
            rig.live(&wake, naming);
        }
        hold_on_record(&rig, 1).await;
        let host = rig.restarted();
        let fresh = RoomWake::new(&host, tokio::runtime::Handle::current());
        assert!(host.bind_named_sink(Arc::clone(&fresh) as Arc<dyn NamedSink>));
        // Nothing is ingested: the room is only opened again.
        host.read_room(&rig.room, |_| ()).expect("reads");
        assert_eq!(
            fresh.expiring.lock().len(),
            1,
            "the hold that stood before the restart expires one window from now"
        );
    }

    #[tokio::test]
    async fn a_naming_counted_twice_and_a_wake_with_no_pair_count_nothing() {
        let rig = rig(21);
        let wake = rig.wake();
        // Twenty-one deliveries of 19 distinct namings: a repeat is not a second wake.
        for naming in &rig.namings[..19] {
            rig.live(&wake, naming);
        }
        rig.live(&wake, &rig.namings[3]);
        rig.live(&wake, &rig.namings[7]);
        assert!(!rig.held(&wake));
        // Catch-up and contributions carry no pair: they are not counted either.
        let other = rig.wake();
        for naming in &rig.namings[..21] {
            other.named_with(&rig.room, naming, &rig.kira, None);
            while other.queues.lock().pop().is_some() {}
        }
        assert!(!rig.held(&other));
        assert_eq!(rig.standing(), 0);
    }

    #[tokio::test]
    async fn only_the_wakers_own_progress_starts_a_fresh_series() {
        let rig = rig(21);
        let wake = rig.wake();
        for naming in &rig.namings[..19] {
            rig.live(&wake, naming);
        }
        // Somebody else's progress is not the waker's.
        let stranger = PeerId::from_public_key(&[9; 32]).expect("a peer id");
        wake.progressed(&rig.room, &stranger);
        rig.live(&wake, &rig.namings[19]);
        assert!(rig.held(&wake), "the series was not reset");

        let fresh = rig.wake();
        for naming in &rig.namings[..19] {
            rig.live(&fresh, naming);
        }
        // A take, a release or a contribution by the waker starts the count again.
        fresh.progressed(&rig.room, &rig.kira);
        rig.live(&fresh, &rig.namings[19]);
        assert!(
            !rig.held(&fresh),
            "one wake after progress is the first of a new series"
        );
    }

    #[tokio::test]
    async fn a_standing_hold_is_told_to_the_sink_and_gets_one_scheduled_expiry() {
        let rig = rig(20);
        let wake = rig.wake();
        for naming in &rig.namings[..20] {
            rig.live(&wake, naming);
        }
        hold_on_record(&rig, 1).await;
        // The sink is told, as it is after every change of the record, which holds stand.
        let standing = rig.host.standing_wake_holds(&rig.room).expect("reads");
        wake.holds(&rig.room, &standing);
        wake.holds(&rig.room, &standing);
        assert!(rig.held(&wake));
        assert_eq!(
            wake.expiring.lock().len(),
            1,
            "scheduled once, however often told"
        );
        assert!(wake.expiring.lock().contains(&standing[0].hold));
    }

    #[tokio::test(start_paused = true)]
    async fn a_scheduled_expiry_releases_the_hold_on_the_window_boundary_with_nothing_said() {
        let rig = rig(20);
        let wake = rig.wake();
        for naming in &rig.namings[..20] {
            rig.live(&wake, naming);
        }
        hold_on_record(&rig, 1).await;
        let standing = rig.host.standing_wake_holds(&rig.room).expect("reads");
        wake.holds(&rig.room, &standing);
        // The expiry task must start its timer before the clock moves: a timer started after
        // the advance ends one whole window late.
        for _ in 0..1_000 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(WAKE_WINDOW - std::time::Duration::from_secs(1)).await;
        for _ in 0..1_000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            rig.standing(),
            1,
            "one second before the boundary it stands"
        );
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        // Virtual time: a timer tick lets the expiry task run and its blocking release finish
        // (the clock stands still while blocking work runs). One virtual second at most, so
        // a hold released later than its boundary fails.
        for _ in 0..1_000 {
            if rig.standing() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            std::thread::yield_now();
        }
        assert_eq!(rig.standing(), 0, "the scheduled expiry released the hold");
        assert!(
            !rig.held(&wake),
            "its series starts fresh once the record shows it ended"
        );
    }

    fn naming(byte: u8) -> EntryHash {
        EntryHash::from_hash(Hash32::of(&[byte, 1]))
    }

    #[test]
    fn a_room_queues_at_most_eight_namings_and_a_naming_waits_once() {
        let mut queues = Queues::default();
        for n in 0..8 {
            assert!(queues.push(room(1), naming(n)), "{n}");
        }
        assert_eq!(MAX_QUEUED_PER_ROOM, 8);
        assert!(!queues.push(room(1), naming(100)), "the ninth is refused");
        assert!(
            queues.push(room(1), naming(0)),
            "one that waits is not a second"
        );
        assert!(
            queues.push(room(2), naming(100)),
            "another room has its own"
        );
        let mut taken = 0;
        while queues.pop().is_some() {
            taken += 1;
        }
        assert_eq!(taken, MAX_QUEUED_PER_ROOM + 1);
        assert!(
            queues.push(room(1), naming(100)),
            "room again after it drained"
        );
    }

    #[test]
    fn rooms_are_served_in_turn_so_one_cannot_starve_another() {
        let mut queues = Queues::default();
        for n in 0..3 {
            queues.push(room(1), naming(n));
        }
        queues.push(room(2), naming(50));
        let rooms: Vec<RoomId> =
            std::iter::from_fn(|| queues.pop().map(|(room, _)| room)).collect();
        assert_eq!(rooms, vec![room(1), room(2), room(1), room(1)]);
    }
}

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

use std::collections::{HashMap, VecDeque};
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
    Concern, EntryHash, EntryStatus, Hash32, MAX_SHARED_BODY_BYTES, NamedSink, RoomHost, RoomId,
    WakeClass,
};
use crate::domain::models::{PeerId, RoomPrincipal};
use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

/// Namings that may wait for one room's turn; the next is refused at once.
pub(super) const MAX_QUEUED_PER_ROOM: usize = 8;

/// Namings of one room by one member that may wake this host's agent in an hour, and in a day.
/// A host-local bound that stands until the wake limit of 28.6: its numbers are the PRD's
/// "20 in 10 minutes" (ADR-28-2-01) widened to the hour, and five times that for the day, so
/// that it is looser than the rule it precedes. Above it a naming is recorded `held`.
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
    host: Weak<RoomHost>,
    queues: Mutex<Queues>,
    limits: Mutex<WakeLimits>,
    work: Arc<Notify>,
    runtime: tokio::runtime::Handle,
}

impl RoomWake {
    fn new(host: &Arc<RoomHost>, runtime: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new(Self {
            host: Arc::downgrade(host),
            queues: Mutex::new(Queues::default()),
            limits: Mutex::new(WakeLimits::default()),
            work: Arc::new(Notify::new()),
            runtime,
        })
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
        if !self
            .limits
            .lock()
            .admit(*room, author, std::time::Instant::now())
        {
            self.refuse(room, naming, WakeClass::Held, "wake limit");
            return;
        }
        if self.queues.lock().push(*room, *naming) {
            self.work.notify_one();
            return;
        }
        self.refuse(room, naming, WakeClass::Refused, "queue full");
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
        self.drive_turn_inner(
            TurnInput::RoomNamed { room, naming },
            ChannelKind::Terminal,
            None,
            TurnOrigin::Room { principal },
            None,
            None,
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
        let report: Arc<dyn Fn(WakeClass) + Send + Sync> =
            Arc::new(move |class| witness.report(class));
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

//! The waiting host's side of the approval fallback (Story 28.5, F3 and F5): which waits it
//! publishes, when, and how it judges the creator's request at the effect.
//!
//! # Publication
//!
//! A tool approval of the session bound to a profile-7 room is published to the room only once
//! it has waited [`PUBLISH_AFTER`] and is still pending: its request ID and class, nothing of the
//! call. A decision, a cancel or a local answer clears its own wait at once and no other. What
//! the record says and what the runtime holds are compared on every tick, so a restart, a lost
//! event or a lagged gate leaves no wait open for a call that is gone.
//!
//! # Consumption
//!
//! The creator's host asks for the exact call ([`FallbackBackend::detail`]) and answers
//! ([`FallbackBackend::answer`]). This host decides each time, from its own state: the room's
//! record read fresh, this host's own continuous threshold, the local permission, and the
//! approval runtime's own pending table, where one write lock decides the race with the local
//! writer. Nothing is believed because the request says so, and a request that is refused
//! consumes nothing. An offer is private to this host's table: an exact call, the fingerprint
//! and the occurrence it names, and the creator it was shown to. The text never enters the
//! record, a log, a debug line or the agent's context.
//!
//! The room's authority gate serialises a final answer with every local commit that may change
//! authority; the gate is never held across network I/O. A consumed answer is journalled (see
//! `room_approval_journal`) before the entries are written, and the journal can only write
//! entries; it never releases a call.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use rand_core::{OsRng, RngCore};

use super::AttachServer;
use super::guest_dialogs::RoomApprovalObserver;
use super::room_approval_journal::{Journal, Owed};
use crate::adapters::share::PrivateText;
use crate::adapters::share::wire::MAX_OFFER_TEXT_BYTES;
use crate::adapters::shared_room::wire::FallbackRefusal;
use crate::adapters::shared_room::{
    ApprovalLink, Detail, EntryHash, FallbackBackend, FallbackOutcome, PrivateOffer, RoomAnswer,
    RoomHost, RoomId, WaitClass,
};
use crate::domain::models::invocation_fingerprint::InvocationFingerprint;
use crate::domain::models::{Conversation, PeerId, RequestId, RoomPrincipal, ToolRisk};
use crate::domain::services::approval_runtime::{
    ApprovalRuntime, ConsumeAuthority, ConsumeRefusal, GuestExpect, GuestOutcome, PendingReview,
    RoomScope, WaitKind,
};

/// The exact call as its reviewer reads it: the tool and its input as JSON. `None` when it
/// cannot be shown whole (a control character in the tool name, or over the bound).
fn call_text(review: &PendingReview) -> Option<String> {
    if review.tool.chars().any(char::is_control) {
        return None;
    }
    let input = serde_json::to_string_pretty(&*review.input).ok()?;
    let text = format!("{}\n{input}", review.tool);
    (text.len() <= MAX_OFFER_TEXT_BYTES).then_some(text)
}

/// How long a tool approval waits before it is published to the room.
pub(super) const PUBLISH_AFTER: Duration = Duration::from_secs(300);
/// The longest the tick sleeps when nothing is due: events wake it sooner.
const IDLE_TICK: Duration = Duration::from_secs(30);
/// Offers one host holds at once: a creator has at most a few waits under review.
const MAX_OFFERS: usize = 64;

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// One wait this host published, with the identity of the pending call it stands for.
struct Published {
    room: RoomId,
    wait: EntryHash,
    class: WaitClass,
    /// The runtime's number for the occurrence that was waiting when it was published.
    instance: u64,
    /// The original identity of an ordinary call: what a deny, with no detail, is bound to.
    identity: Option<(InvocationFingerprint, ToolRisk)>,
}

/// What this host showed one creator of one wait.
struct Offer {
    id: String,
    instance: u64,
    fp: InvocationFingerprint,
    risk: ToolRisk,
}

#[derive(Default)]
struct State {
    runtime: Option<Weak<ApprovalRuntime>>,
    published: HashMap<RequestId, Published>,
    offers: HashMap<(EntryHash, PeerId), Offer>,
    /// Requests whose answer is being consumed: their close publishes nothing of its own.
    consuming: HashSet<RequestId>,
    /// The instant the deadlock clock will next reach its threshold, while it runs: the clients
    /// are told when it passes.
    boundary: Option<Instant>,
}

pub(super) struct RoomApprovals {
    host: Arc<RoomHost>,
    conversation: Arc<tokio::sync::Mutex<Conversation>>,
    notice: Arc<dyn Fn(String) + Send + Sync>,
    now: Clock,
    state: Mutex<State>,
    journal: Mutex<Journal>,
    /// Serialises publication: the tick, a close and a consumed answer's entries.
    serial: tokio::sync::Mutex<()>,
    /// The room authority gate (see the module docs).
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Bumped by every local commit that passed the gate and every change of the record: an
    /// answer on its way to its effect carries the value it was judged under.
    generation: AtomicU64,
    /// The session whose approvals stay home, when it is bound to a profile-7 room.
    routed: RwLock<Option<String>>,
    wake: Arc<tokio::sync::Notify>,
}

fn class_of(kind: WaitKind) -> WaitClass {
    match kind {
        WaitKind::Ordinary => WaitClass::Ordinary,
        WaitKind::Elevated => WaitClass::Elevated,
        WaitKind::Consent => WaitClass::Consent,
    }
}

fn refusal_of(refusal: ConsumeRefusal) -> FallbackRefusal {
    match refusal {
        ConsumeRefusal::Gone => FallbackRefusal::UnknownWait,
        ConsumeRefusal::Changed => FallbackRefusal::Stale,
        ConsumeRefusal::NotEligible => FallbackRefusal::NotPermitted,
        ConsumeRefusal::Fenced => FallbackRefusal::Fenced,
    }
}

impl RoomApprovals {
    pub(super) fn new(
        host: Arc<RoomHost>,
        conversation: Arc<tokio::sync::Mutex<Conversation>>,
        notice: Arc<dyn Fn(String) + Send + Sync>,
        now: Clock,
    ) -> Arc<Self> {
        let journal = Journal::open(host.data_dir());
        Arc::new(Self {
            host,
            conversation,
            notice,
            now,
            state: Mutex::new(State::default()),
            journal: Mutex::new(journal),
            serial: tokio::sync::Mutex::new(()),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            generation: AtomicU64::new(0),
            routed: RwLock::new(None),
            wake: Arc::new(tokio::sync::Notify::new()),
        })
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&RoomHost) -> T + Send + 'static,
    ) -> Option<T> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || work(&host)).await.ok()
    }

    fn runtime(&self) -> Option<Arc<ApprovalRuntime>> {
        self.state.lock().runtime.as_ref().and_then(Weak::upgrade)
    }

    /// The session, its room and the room's scope, when the session is bound to a room of
    /// profile 7 or later. Also refreshes which session's approvals stay home.
    async fn binding(&self) -> Option<(String, RoomId, RoomScope)> {
        let session = self.conversation.lock().await.id.clone();
        let asked = session.clone();
        let found = self
            .blocking(move |host| {
                let room = host.approval_room_of(&asked).ok()?;
                let (_, version) = host.approval_creator(&room).ok()?;
                (version >= 7).then_some(room)
            })
            .await
            .flatten();
        let Some(room) = found else {
            *self.routed.write() = None;
            return None;
        };
        *self.routed.write() = Some(session.clone());
        let principal = RoomPrincipal::new(&room.to_hex())?;
        let scope = RoomScope {
            principal,
            conversation: session.clone(),
        };
        Some((session, room, scope))
    }

    /// Publish what is due, clear what is over and repair what is owed, as of `now`. Returns
    /// when the next publication falls due, if one waits.
    pub(super) async fn tick(&self, now: Instant) -> Option<Duration> {
        let _serial = self.serial.lock().await;
        let (session, room, scope) = self.binding().await?;
        let boundary = self.watch_boundary(&room, now).await;
        let publication = self.publish_due(now, session, room, scope).await;
        match (boundary, publication) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Tell the attached clients when the deadlock clock of `room` reaches its threshold: the
    /// view they hold was painted before it, and nothing else in a silent room would make them
    /// read it again. Returns how long until the next such instant, if the clock runs.
    async fn watch_boundary(&self, room: &RoomId, now: Instant) -> Option<Duration> {
        let at = *room;
        let boundary = self
            .blocking(move |host| host.approval_boundary(&at, now))
            .await?;
        let crossed = {
            let mut state = self.state.lock();
            let crossed = state.boundary.is_some_and(|due| due <= now);
            state.boundary = boundary;
            crossed
        };
        if crossed {
            self.host.invites_changed();
        }
        boundary.map(|due| due.saturating_duration_since(now))
    }

    async fn publish_due(
        &self,
        now: Instant,
        session: String,
        room: RoomId,
        scope: RoomScope,
    ) -> Option<Duration> {
        self.repair(&room).await;
        // No runtime yet (a restart, before the first request) is nothing pending: what the
        // record still holds of this host is cleared below.
        let runtime = self.runtime();
        let waits = match &runtime {
            Some(runtime) => runtime.pending_room_waits(&session, now).await,
            None => Vec::new(),
        };
        let mut next: Option<Duration> = None;
        for wait in &waits {
            let published = self
                .state
                .lock()
                .published
                .get(&wait.id)
                .map(|held| held.instance);
            if published == Some(wait.instance) {
                continue;
            }
            if wait.age < PUBLISH_AFTER {
                let due = PUBLISH_AFTER - wait.age;
                next = Some(next.map_or(due, |soonest| soonest.min(due)));
                continue;
            }
            // A different occurrence under the same id: the old wait is over.
            let old = self.state.lock().published.remove(&wait.id);
            if let Some(old) = old {
                self.forget(&old);
                self.clear(old.room, old.wait).await;
            }
            let identity = if wait.kind == WaitKind::Ordinary
                && let Some(runtime) = &runtime
            {
                runtime
                    .room_call(&wait.id, &scope)
                    .await
                    .filter(|call| call.eligible && call.instance == wait.instance)
                    .map(|call| (call.fp, call.review.risk))
            } else {
                None
            };
            if wait.kind == WaitKind::Ordinary && identity.is_none() {
                // Decided or replaced between the two reads: nothing to publish.
                continue;
            }
            let (id, class) = (wait.id.0.clone(), class_of(wait.kind));
            let at = room;
            let Some(Ok(entry)) = self
                .blocking(move |host| host.approval_publish_wait(&at, &id, class))
                .await
            else {
                continue;
            };
            self.state.lock().published.insert(
                wait.id.clone(),
                Published {
                    room,
                    wait: entry,
                    class,
                    instance: wait.instance,
                    identity,
                },
            );
        }
        // Published and no longer waiting, or waiting as another occurrence: clear its own wait.
        let live: HashMap<&RequestId, u64> =
            waits.iter().map(|wait| (&wait.id, wait.instance)).collect();
        let gone: Vec<RequestId> = {
            let state = self.state.lock();
            state
                .published
                .iter()
                .filter(|(id, held)| {
                    live.get(id) != Some(&held.instance) && !state.consuming.contains(*id)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in gone {
            let removed = self.state.lock().published.remove(&id);
            if let Some(held) = removed {
                self.forget(&held);
                self.clear(held.room, held.wait).await;
            }
        }
        // The record's open waits of this host that nothing here stands behind (a restart, a
        // lost event): cleared, so the room never shows a wait for a call that is gone.
        let at = room;
        if let Some(Ok(open)) = self
            .blocking(move |host| host.approval_open_waits(&at))
            .await
        {
            let known: HashSet<EntryHash> = {
                let state = self.state.lock();
                state.published.values().map(|held| held.wait).collect()
            };
            let owed: HashSet<EntryHash> = self
                .journal
                .lock()
                .rows()
                .into_iter()
                .map(|row| row.wait)
                .collect();
            for stray in open {
                if !known.contains(&stray.wait) && !owed.contains(&stray.wait) {
                    self.clear(room, stray.wait).await;
                }
            }
        }
        next
    }

    fn forget(&self, held: &Published) {
        self.state
            .lock()
            .offers
            .retain(|(wait, _), _| *wait != held.wait);
    }

    async fn clear(&self, room: RoomId, wait: EntryHash) {
        let _ = self
            .blocking(move |host| host.approval_publish_clear(&room, wait))
            .await;
    }

    /// Write what the journal owes this room, and settle each row whose entries stand.
    async fn repair(&self, room: &RoomId) {
        let rows = self.journal.lock().rows();
        for row in rows.into_iter().filter(|row| row.room == *room) {
            let (at, wait, creator, outcome, authority) = (
                row.room,
                row.wait,
                row.creator.clone(),
                row.outcome,
                row.authority,
            );
            if !row.applied {
                let done = self
                    .blocking(move |host| {
                        host.approval_applied_recorded(&at, &wait).unwrap_or(false)
                            || host
                                .approval_publish_applied(&at, wait, creator, outcome, authority)
                                .is_ok()
                    })
                    .await
                    .unwrap_or(false);
                if done {
                    self.journal.lock().mark(&wait, true, false);
                } else {
                    continue;
                }
            }
            if !row.cleared {
                let done = self
                    .blocking(move |host| {
                        host.approval_clear_recorded(&at, &wait).unwrap_or(false)
                            || host.approval_publish_clear(&at, wait).is_ok()
                    })
                    .await
                    .unwrap_or(false);
                if done {
                    self.journal.lock().mark(&wait, false, true);
                }
            }
        }
    }

    /// The background task: wakes on the record, on the approval lifecycle and when a wait falls
    /// due. Ends with the daemon.
    pub(super) async fn run(weak: Weak<Self>) {
        let Some(this) = weak.upgrade() else { return };
        let mut record = this.host.watch_record();
        drop(this);
        loop {
            let Some(this) = weak.upgrade() else { return };
            let delay = this
                .tick((this.now)())
                .await
                .unwrap_or(IDLE_TICK)
                .min(IDLE_TICK);
            let notify = Arc::clone(&this.wake);
            drop(this);
            let wake = notify.notified();
            tokio::pin!(wake);
            // Registered before the sleep, so a wake between the tick and here is not lost.
            wake.as_mut().enable();
            tokio::select! {
                () = &mut wake => {}
                changed = record.changed() => {
                    if changed.is_err() { return; }
                    if let Some(this) = weak.upgrade() {
                        this.generation.fetch_add(1, Ordering::SeqCst);
                    }
                }
                () = tokio::time::sleep(delay.max(Duration::from_millis(50))) => {}
            }
        }
    }

    fn issue_offer_id() -> String {
        let mut bytes = [0_u8; 8];
        OsRng.fill_bytes(&mut bytes);
        hex::encode(bytes)
    }

    /// The published wait `wait` of `room`, with its request id: this host's own, still held.
    fn published_wait(
        &self,
        room: &RoomId,
        wait: &EntryHash,
    ) -> Option<(
        RequestId,
        WaitClass,
        u64,
        Option<(InvocationFingerprint, ToolRisk)>,
    )> {
        let state = self.state.lock();
        state
            .published
            .iter()
            .find(|(_, held)| held.wait == *wait && held.room == *room)
            .map(|(id, held)| (id.clone(), held.class, held.instance, held.identity))
    }

    /// This host's own judgment of a creator's request: the whole of authority except the call.
    async fn stand(&self, signer: &PeerId, room: &RoomId) -> Result<(), FallbackRefusal> {
        let (signer, room, now) = (signer.clone(), *room, (self.now)());
        self.blocking(move |host| host.approval_standing(&room, &signer, now))
            .await
            .unwrap_or(Err(FallbackRefusal::Unavailable))
    }

    async fn scope_of(&self, room: &RoomId) -> Result<RoomScope, FallbackRefusal> {
        let conversation = self.conversation.lock().await.id.clone();
        let bound = {
            let (asked, at) = (conversation.clone(), *room);
            self.blocking(move |host| host.approval_room_of(&asked).ok() == Some(at))
                .await
                .unwrap_or(false)
        };
        let principal = RoomPrincipal::new(&room.to_hex());
        match (bound, principal) {
            (true, Some(principal)) => Ok(RoomScope {
                principal,
                conversation,
            }),
            _ => Err(FallbackRefusal::Unavailable),
        }
    }
}

#[async_trait]
impl RoomApprovalObserver for RoomApprovals {
    async fn requested(&self, runtime: &Arc<ApprovalRuntime>, _id: &RequestId) {
        self.state.lock().runtime = Some(Arc::downgrade(runtime));
        self.wake.notify_one();
    }

    async fn closed(&self, id: &RequestId) {
        if self.state.lock().consuming.contains(id) {
            return;
        }
        let _serial = self.serial.lock().await;
        let removed = self.state.lock().published.remove(id);
        if let Some(held) = removed {
            self.forget(&held);
            self.clear(held.room, held.wait).await;
        }
        self.wake.notify_one();
    }

    async fn reconcile(&self, runtime: &Arc<ApprovalRuntime>) {
        self.state.lock().runtime = Some(Arc::downgrade(runtime));
        self.wake.notify_one();
    }

    fn routes_home(&self, conversation: &str) -> bool {
        self.routed.read().as_deref() == Some(conversation)
    }

    async fn commit_gate(&self) -> Box<dyn Send> {
        let held = Arc::clone(&self.gate).lock_owned().await;
        self.generation.fetch_add(1, Ordering::SeqCst);
        Box::new(held)
    }
}

#[async_trait]
impl FallbackBackend for RoomApprovals {
    async fn detail(
        &self,
        signer: &PeerId,
        room: &RoomId,
        wait: EntryHash,
    ) -> Result<PrivateOffer, FallbackRefusal> {
        // Authority first: not one byte of the call is read before it holds.
        self.stand(signer, room).await?;
        let scope = self.scope_of(room).await?;
        let (id, class, instance, _) = self
            .published_wait(room, &wait)
            .ok_or(FallbackRefusal::UnknownWait)?;
        if class != WaitClass::Ordinary {
            return Err(FallbackRefusal::NotPermitted);
        }
        let runtime = self.runtime().ok_or(FallbackRefusal::Unavailable)?;
        let call = runtime
            .room_call(&id, &scope)
            .await
            .filter(|call| call.instance == instance)
            .ok_or(FallbackRefusal::UnknownWait)?;
        if !call.eligible {
            return Err(FallbackRefusal::NotPermitted);
        }
        // Whole or not at all: a call that cannot be shown whole cannot be allowed from here.
        let Some(text) = call_text(&call.review) else {
            self.state.lock().offers.remove(&(wait, signer.clone()));
            return Ok(PrivateOffer {
                room: *room,
                wait,
                detail: Detail::Unavailable,
            });
        };
        let offer = Self::issue_offer_id();
        {
            let mut state = self.state.lock();
            if state.offers.len() >= MAX_OFFERS
                && !state.offers.contains_key(&(wait, signer.clone()))
            {
                return Err(FallbackRefusal::Busy);
            }
            // One open offer per wait and creator: a new review replaces the old one.
            state.offers.insert(
                (wait, signer.clone()),
                Offer {
                    id: offer.clone(),
                    instance: call.instance,
                    fp: call.fp,
                    risk: call.review.risk,
                },
            );
        }
        Ok(PrivateOffer {
            room: *room,
            wait,
            detail: Detail::Exact {
                text: PrivateText::new(text),
                offer,
            },
        })
    }

    async fn answer(
        &self,
        signer: &PeerId,
        room: &RoomId,
        wait: EntryHash,
        choice: RoomAnswer,
    ) -> Result<(), FallbackRefusal> {
        self.stand(signer, room).await?;
        let scope = self.scope_of(room).await?;
        let (id, class, instance, identity) = self
            .published_wait(room, &wait)
            .ok_or(FallbackRefusal::UnknownWait)?;
        if class != WaitClass::Ordinary {
            return Err(FallbackRefusal::NotPermitted);
        }
        let runtime = self.runtime().ok_or(FallbackRefusal::Unavailable)?;
        // What the answer is bound to. An allow rides the offer this creator was shown for this
        // wait and nothing else; a deny rides the identity the wait was published with.
        let (fp, risk, outcome) = match &choice {
            RoomAnswer::AllowOnce(decision) => {
                let mut state = self.state.lock();
                let key = (wait, signer.clone());
                let offer = state.offers.get(&key).ok_or(FallbackRefusal::Stale)?;
                if offer.id != decision.offer_id
                    || offer.instance != instance
                    || identity.is_none_or(|(fp, risk)| fp != offer.fp || risk != offer.risk)
                {
                    return Err(FallbackRefusal::Stale);
                }
                let bound = (offer.fp, offer.risk);
                // Single use, whatever becomes of it.
                state.offers.remove(&key);
                (bound.0, bound.1, GuestOutcome::AllowOnce)
            }
            RoomAnswer::Deny => {
                let (fp, risk) = identity.ok_or(FallbackRefusal::NotPermitted)?;
                (fp, risk, GuestOutcome::Deny)
            }
        };
        let tool: String = runtime
            .room_call(&id, &scope)
            .await
            .map(|call| call.review.tool.chars().take(64).collect())
            .unwrap_or_default();
        // The gate orders this answer against every local commit that may change authority.
        // It is taken before the pending table and never held across the network.
        let gate = Arc::clone(&self.gate).lock_owned().await;
        self.stand(signer, room).await?;
        let judged = self.generation.load(Ordering::SeqCst);
        let fence = || self.generation.load(Ordering::SeqCst) == judged;
        self.state.lock().consuming.insert(id.clone());
        let expect = GuestExpect {
            fp,
            risk,
            fence_live: &fence,
        };
        let authority = ConsumeAuthority::RoomFallback {
            scope: &scope,
            instance,
        };
        let consumed = runtime
            .resolve_guarded_as(&id, &authority, &expect, outcome)
            .await;
        if let Err(refusal) = consumed {
            self.state.lock().consuming.remove(&id);
            return Err(refusal_of(refusal));
        }
        // From here the call is decided and the record owes its entries; the journal keeps the
        // debt before the gate is let go.
        let recorded = match choice {
            RoomAnswer::AllowOnce(_) => FallbackOutcome::AllowOnce,
            RoomAnswer::Deny => FallbackOutcome::Deny,
        };
        // The authority the answer was accepted under, taken under the gate: a handover that
        // arrives before the record is written or repaired does not void it.
        let authority = self.host.approval_authority_of(room, signer).ok().flatten();
        let owed = Owed {
            room: *room,
            wait,
            creator: signer.clone(),
            outcome: recorded,
            authority,
            applied: false,
            cleared: false,
        };
        let kept = self.journal.lock().add(owed);
        drop(gate);
        if !kept {
            // Decided, but the debt is only in memory: say so in the log, and write it now.
            tracing::warn!("the room approval journal could not be written");
        }
        {
            let _serial = self.serial.lock().await;
            if kept {
                self.repair(room).await;
            } else {
                let (at, creator) = (*room, signer.clone());
                let _ = self
                    .blocking(move |host| {
                        host.approval_publish_applied(&at, wait, creator, recorded, authority)
                            .and_then(|_| host.approval_publish_clear(&at, wait))
                    })
                    .await;
            }
            let removed = self.state.lock().published.remove(&id);
            if let Some(held) = removed {
                self.forget(&held);
            }
            self.state.lock().consuming.remove(&id);
        }
        let word = match recorded {
            FallbackOutcome::AllowOnce => "allowed",
            FallbackOutcome::Deny => "denied",
        };
        (self.notice)(format!(
            "The room's creator {word} {tool}{} from the room.",
            if recorded == FallbackOutcome::AllowOnce {
                " once"
            } else {
                ""
            }
        ));
        self.wake.notify_one();
        Ok(())
    }
}

impl AttachServer {
    /// Compose the room fallback on the waiting host: publish waits, serve the creator's
    /// requests through `link`, and route this session's approvals home. Once; `false` when it
    /// was composed already or no room host is bound.
    pub fn bind_room_approvals(self: &Arc<Self>, link: &Arc<ApprovalLink>) -> bool {
        let Some(host) = self.shared_room_host() else {
            return false;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let weak = Arc::downgrade(self);
        let notice: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |text| {
            if let Some(server) = weak.upgrade()
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                runtime.spawn(async move { server.notify_guest_dialog(text).await });
            }
        });
        let approvals = RoomApprovals::new(
            host,
            Arc::clone(&self.conversation),
            notice,
            Arc::new(|| crate::adapters::shared_room::skewed_now(Instant::now())),
        );
        if !self.bind_room_observer(approvals.clone()) {
            return false;
        }
        self.bind_room_fallbacks(link);
        let backend: Arc<dyn FallbackBackend> = approvals.clone();
        if !link.bind_backend(backend) {
            return false;
        }
        runtime.spawn(RoomApprovals::run(Arc::downgrade(&approvals)));
        true
    }
}

#[cfg(test)]
#[path = "room_approvals_tests.rs"]
mod tests;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::IrohPeerTransport;
use crate::adapters::peer_authority;
use crate::adapters::rap::{
    ConversationWire, FrameSettlement, PeerDeliveryError, ReplayReservation, ReplayWindow, Settle,
    StatusDoor, StatusRefusal, StatusReply, VerifiedPeerFrameHandler, VerifyError, read_status,
    verify_envelope_reserved,
};
use crate::adapters::share::door::{ShareDoor, read_share};
use crate::adapters::share::{ShareRefusal, ShareReply};
use crate::adapters::shared_room::wire::{
    LinkError, LinkRefusal, RoomReply, VerifiedHop, decode_link, newer_invite,
};
use crate::adapters::shared_room::{PermitScope, RoomAuthority, RoomOps};
use crate::domain::models::{
    CorrelationId, FeedPosition, FrameOutcome, FrameRefusal, FrameReply, MessageKind, PeerId,
};
use crate::domain::ports::{
    FrameResponder, InboundFrame, PeerInteractionRecorder, PeerTransport, PeerTransportError,
    TransportRefusalRecord,
};
use crate::domain::services::peer_dial::{PeerDialRefusal, PeerDialVerdict};
use crate::domain::services::refusal_quota::{RefusalJournalQuota, RefusalRecordVerdict};

/// Frames one peer may have waiting behind its own in-flight frame. Deeper only
/// buys latency for a peer whose next frame the replay window would refuse
/// anyway while the current one is pending.
const PEER_QUEUE_DEPTH: usize = 8;

/// Concurrently serviced peers. One stalled recipient must not stop the others
/// (that is the point of the per-peer split), but an unadmitted peer must not be
/// able to mint workers without bound either.
pub const MAX_PEER_WORKERS: usize = 64;

/// Worker slots kept free for paired peers. A room-scoped slot (an endpoint that is not paired
/// but is a current member of a room of this host) opens only while fewer than
/// `MAX_PEER_WORKERS - PAIRED_SLOT_RESERVE` workers exist, so no number of introduced members
/// can take the last slots from the operator's own peers.
pub const PAIRED_SLOT_RESERVE: usize = 16;

/// Frames a room-scoped slot takes per second. The rest are dropped before any state is read.
pub const ROOM_FRAMES_PER_SECOND: u32 = 20;

/// Frames one room-scoped endpoint may have waiting behind its in-flight frame.
const ROOM_QUEUE_DEPTH: usize = 2;

/// A room-scoped slot with no frame for this long is given back.
const ROOM_SLOT_IDLE_MS: i64 = 60_000;

/// How often the suppressed-refusal counter is summarized to the log.
///
/// ⛔ The summary is logged, never journaled: a durable record of suppressed
/// volume is exactly the unbounded durable write the quota exists to prevent.
const REFUSAL_SUMMARY_INTERVAL: Duration = Duration::from_secs(300);

/// Owns the accepted-frame receiver and admits each frame through the shared
/// RAP verifier and verified-peer delivery front door.
///
/// Frames are dispatched to one worker per peer: different peers make progress
/// concurrently, while a single peer's frames stay in arrival order because that
/// peer's worker processes them one at a time. Ordering is not an optimisation
/// here — the replay window chains each sender's frames by `prev_hash`, so a
/// reordered pair would be refused as a fork.
pub struct IrohPeerIngress {
    inbound: Mutex<mpsc::Receiver<InboundFrame>>,
    handler: Arc<VerifiedPeerFrameHandler>,
    replay: Arc<Mutex<ReplayWindow>>,
    /// Where an allowlist refusal is journaled. The same sink the delivery front
    /// door uses, taken from the handler rather than injected a second time: two
    /// recorders is one the composition root can forget to wire.
    recorder: Arc<dyn PeerInteractionRecorder>,
    /// The bound on those durable rows (D16).
    quota: Arc<Mutex<RefusalJournalQuota>>,
    workspace: PathBuf,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The paired-conversation front door (Story 26.3). Empty by default: with
    /// nothing bound a conversation frame is refused before any effect, exactly
    /// like a build that has never heard of the kind.
    conversation: std::sync::OnceLock<Arc<ConversationWire>>,
    /// The shared-room front door (Story 28.1). Empty by default: with nothing bound a room
    /// frame is refused exactly like a kind this build has never heard of.
    rooms: std::sync::OnceLock<RoomFrontDoor>,
    /// The guest-link front door (Story 26.4). Empty by default: with nothing bound a share
    /// frame is refused exactly like a kind this build has never heard of.
    shares: std::sync::OnceLock<ShareFrontDoor>,
    /// The roster-status front door (Story 26.5). Empty by default: with nothing bound a status
    /// frame is refused exactly like a kind this build has never heard of.
    status: std::sync::OnceLock<StatusFrontDoor>,
    /// Set while a rebuild of the room authority's member hint runs on a blocking thread.
    hint_refreshing: std::sync::atomic::AtomicBool,
}

/// What ingress needs to dispatch a room frame (AD-2803): this host's own identity for the
/// signed destination, the authority that judges the sender, and the room operations.
struct RoomFrontDoor {
    local: PeerId,
    authority: Arc<dyn RoomAuthority>,
    ops: Arc<dyn RoomOps>,
}

/// What ingress needs to dispatch a share frame: this host's own identity for the signed
/// destination, and the door that judges and serves it.
struct ShareFrontDoor {
    local: PeerId,
    door: Arc<dyn ShareDoor>,
}

/// What ingress needs to dispatch a status frame: this host's own identity for the signed
/// destination, and the door that judges and serves it.
struct StatusFrontDoor {
    local: PeerId,
    door: Arc<dyn StatusDoor>,
}

/// One peer's worker and how it was admitted.
struct Slot {
    sender: mpsc::Sender<InboundFrame>,
    scope: SlotScope,
    window: RateWindow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotScope {
    /// The peer is paired: its slot stays for the life of the ingress, as before.
    Paired,
    /// The peer is not paired and is a member of a room of this host: bounded, rate-limited,
    /// and given back when idle.
    Room,
}

/// What a slot's window made of one frame.
#[derive(PartialEq, Eq)]
enum Take {
    /// Inside the current one-second window.
    Within,
    /// The first frame of a new window: the slot's standing is judged again.
    Rolled,
    /// A room slot over its rate: the frame is dropped before any state is read.
    Over,
}

/// Frames taken in the current one-second window, on the ingress clock.
struct RateWindow {
    started_ms: i64,
    taken: u32,
    /// The last frame this slot took. A dropped frame does not move it.
    last_ms: i64,
}

impl RateWindow {
    fn new(now_ms: i64) -> Self {
        Self {
            started_ms: now_ms,
            taken: 0,
            last_ms: now_ms,
        }
    }

    fn take(&mut self, now_ms: i64, limited: bool) -> Take {
        // A clock that went backwards opens a new window rather than freezing the old one.
        let rolled = now_ms < self.started_ms || now_ms - self.started_ms >= 1_000;
        if rolled {
            self.started_ms = now_ms;
            self.taken = 0;
        }
        if limited && self.taken >= ROOM_FRAMES_PER_SECOND {
            return Take::Over;
        }
        self.taken = self.taken.saturating_add(1);
        self.last_ms = now_ms;
        if rolled { Take::Rolled } else { Take::Within }
    }
}

impl Slot {
    fn is_free(&self, now_ms: i64) -> bool {
        self.sender.is_closed()
            || (self.scope == SlotScope::Room
                && now_ms.saturating_sub(self.window.last_ms) >= ROOM_SLOT_IDLE_MS)
    }
}

/// One admitted frame: its committed feed sequence and the receiver's
/// application answer, when the front door gave one.
struct Admitted {
    sequence: u64,
    answer: Option<String>,
}

impl std::fmt::Debug for IrohPeerIngress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IrohPeerIngress")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl IrohPeerIngress {
    pub fn new(
        transport: Arc<IrohPeerTransport>,
        handler: Arc<VerifiedPeerFrameHandler>,
        workspace: PathBuf,
    ) -> Result<Self, PeerTransportError> {
        Self::with_now(transport, handler, workspace, || {
            crate::domain::clock::Clock::wall_now_ms(&crate::domain::clock::SystemClock::default())
        })
    }

    /// Construct an ingress with an injected clock for hermetic verification.
    pub fn with_now(
        transport: Arc<IrohPeerTransport>,
        handler: Arc<VerifiedPeerFrameHandler>,
        workspace: PathBuf,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Result<Self, PeerTransportError> {
        Ok(Self::with_inbound(
            transport.inbound()?,
            handler,
            workspace,
            now,
        ))
    }

    /// Compose an ingress over an already-owned frame receiver.
    ///
    /// The transport's whole contribution to this type is that receiver, so this
    /// is the seam a hermetic test uses to drive verification, admission and the
    /// real delivery front door without binding a QUIC endpoint. It is not a
    /// bypass: every frame still travels the same `process_frame` path the
    /// production listener uses.
    pub fn with_inbound(
        inbound: mpsc::Receiver<InboundFrame>,
        handler: Arc<VerifiedPeerFrameHandler>,
        workspace: PathBuf,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            inbound: Mutex::new(inbound),
            recorder: handler.recorder(),
            handler,
            replay: Arc::new(Mutex::new(ReplayWindow::default())),
            quota: Arc::new(Mutex::new(RefusalJournalQuota::new())),
            workspace,
            now: Arc::new(now),
            conversation: std::sync::OnceLock::new(),
            rooms: std::sync::OnceLock::new(),
            shares: std::sync::OnceLock::new(),
            status: std::sync::OnceLock::new(),
            hint_refreshing: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Bind the guest-link front door. `local` is this host's own `PeerId`: a share frame's
    /// signed destination must be it. Single-shot: a second binding is refused, never swapped
    /// in. Nothing in the default composition calls this, and with shares unbound a share
    /// frame is refused like any other kind this ingress does not carry.
    pub fn bind_shares(&self, local: PeerId, door: Arc<dyn ShareDoor>) -> bool {
        self.shares.set(ShareFrontDoor { local, door }).is_ok()
    }

    /// Bind the roster-status front door. `local` is this host's own `PeerId`: a status frame's
    /// signed destination must be it. Single-shot: a second binding is refused, never swapped
    /// in. Nothing in the default composition calls this, and with status unbound a status
    /// frame is refused like any other kind this ingress does not carry.
    pub fn bind_status(&self, local: PeerId, door: Arc<dyn StatusDoor>) -> bool {
        self.status.set(StatusFrontDoor { local, door }).is_ok()
    }

    /// Bind the shared-room front door. `local` is this host's own `PeerId`: a room frame's
    /// signed destination must be it. Single-shot: a second binding is refused, never swapped
    /// in. Nothing in the default composition calls this, and with rooms unbound a room frame
    /// is refused like any other kind this ingress does not carry.
    pub fn bind_rooms(
        &self,
        local: PeerId,
        authority: Arc<dyn RoomAuthority>,
        ops: Arc<dyn RoomOps>,
    ) -> bool {
        self.rooms
            .set(RoomFrontDoor {
                local,
                authority,
                ops,
            })
            .is_ok()
    }

    /// Bind the paired-conversation front door. Single-shot: a second binding is
    /// refused, never swapped in. Nothing in the default composition calls this.
    pub fn bind_conversation(&self, wire: Arc<ConversationWire>) -> bool {
        self.conversation.set(wire).is_ok()
    }

    /// Refusals counted in memory instead of journaled, for the bound's own
    /// ratchet. ⛔ Not an operator surface: no shipped copy reports this.
    pub async fn suppressed_refusals(&self) -> u64 {
        self.quota.lock().await.suppressed()
    }

    /// Accept and process one frame, returning its committed feed sequence.
    pub async fn accept_next(&self) -> Result<u64, PeerIngressError> {
        let frame = self.next_frame().await.ok_or(PeerTransportError::Closed)?;
        self.process_frame(frame).await
    }

    /// Admit one frame of `MessageKind::Conversation` through the bound front
    /// door. The replay reservation is settled by what the front door says: taken
    /// (commit), not taken (roll back), or still being decided (committed now, so the
    /// frame cannot be replayed and the peer's other frames are not suspended behind
    /// an open consent card; the decision settles on its own as late evidence), or
    /// refused for good after a decision (committed too: a refused submission is spent).
    async fn admit_conversation(
        &self,
        wire: &Arc<ConversationWire>,
        frame: InboundFrame,
        reservation: ReplayReservation,
    ) -> Result<Admitted, PeerIngressError> {
        let sequence = frame.envelope.header.sequence;
        let handled = wire
            .handle(frame.peer_id, frame.envelope, (self.now)())
            .await;
        let reply = handled.reply;
        match handled.settle {
            Settle::Commit => {
                let committed = self.replay.lock().await.commit(reservation);
                debug_assert!(committed, "owned replay reservation must still be pending");
                Ok(Admitted {
                    sequence,
                    answer: reply.answer,
                })
            }
            Settle::Rollback => {
                self.replay.lock().await.rollback(&reservation);
                Err(PeerIngressError::Conversation(reply))
            }
            Settle::Pending | Settle::Spent => {
                let committed = self.replay.lock().await.commit(reservation);
                debug_assert!(committed, "owned replay reservation must still be pending");
                Err(PeerIngressError::Conversation(reply))
            }
        }
    }

    /// Dispatch accepted frames to per-peer workers until shutdown or close.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) -> Result<(), PeerIngressError> {
        let mut workers: HashMap<PeerId, Slot> = HashMap::new();
        let mut tasks = JoinSet::new();
        let mut summary = tokio::time::interval(REFUSAL_SUMMARY_INTERVAL);
        summary.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick fires immediately and would summarize nothing.
        summary.tick().await;

        loop {
            let frame = tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = summary.tick() => {
                    self.log_refusal_summary().await;
                    continue;
                }
                frame = self.next_frame() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };

            // A worker exits when its peer's sender is dropped; reap those slots
            // before deciding whether the cap has been reached. A room-scoped slot
            // that has been idle for a minute is given back the same way.
            let now = (self.now)();
            workers.retain(|_, slot| !slot.is_free(now));
            // The workers that ended are finished tasks: take their cells out of the set.
            while tasks.try_join_next().is_some() {}

            let total = workers.len();
            let peer = frame.peer_id.clone();
            let slot = match workers.entry(peer.clone()) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(vacant) => {
                    match self.open_slot(total, &frame, now, &mut tasks).await {
                        Some(slot) => vacant.insert(slot),
                        None => continue,
                    }
                }
            };

            let take = slot.window.take(now, slot.scope == SlotScope::Room);
            if take == Take::Over {
                tracing::warn!(
                    peer = %peer,
                    "peer frame dropped: this room endpoint is over its frame rate"
                );
                continue;
            }
            // With a room door bound and rooms on, a slot's standing is decided when it is
            // opened and again once per window: a peer that was revoked or removed does not keep
            // an unlimited or unbounded slot, and one that has become paired gets a paired slot
            // with its next frame. Without that — no door, or rooms off — a slot lives as it
            // always did, and every frame of a revoked peer meets the allowlist refusal and its
            // quota-bounded row (AC5, 18.4b).
            let mut doomed = false;
            let rooms_on = self
                .rooms
                .get()
                .is_some_and(|door| door.authority.enabled());
            if take == Take::Rolled && rooms_on {
                let is_room_frame = frame.envelope.header.kind == MessageKind::Room;
                if self.dialable(&peer).await {
                    slot.scope = SlotScope::Paired;
                } else if is_room_frame && self.room_member(&peer) {
                    slot.scope = SlotScope::Room;
                } else {
                    // No standing left. This frame still reaches the worker, which refuses it
                    // as any frame from a peer that is not admitted; the slot ends with it.
                    doomed = true;
                }
            }
            if let Err(error) = slot.sender.try_send(frame) {
                tracing::warn!(error = %error, "peer frame refused: peer queue is full");
            }
            if doomed {
                workers.remove(&peer);
            }
        }

        // Dropping the senders lets each worker finish the frame it holds and
        // drain what it already accepted, rather than losing it mid-delivery.
        drop(workers);
        while tasks.join_next().await.is_some() {}
        self.log_refusal_summary().await;
        Ok(())
    }

    /// Mint the worker for a peer that has none, or refuse the frame that asked for one.
    ///
    /// ⚑ DF-18-4d-PREADMISSION-WORKER-SLOTS, closed here. A worker used to be minted **before**
    /// `admit_frame` read the allowlist, so sixty-four unadmitted stranger keys could pin every
    /// slot and lock out every peer the operator actually pinned — a denial of service that
    /// needs no signature and no admission. The allowlist is consulted before a slot is
    /// *created*, ⛔ never instead of the per-frame check in `admit_frame`: that one stays,
    /// because a revocation must take effect on an already-open connection (AC5, 18.4b), and a
    /// slot that exists is not a frame that was admitted.
    ///
    /// An endpoint that is not paired may hold a **room-scoped** slot, only for a frame of kind
    /// `Room`, only with a room host bound, only while it is a current member of a room of this
    /// host (the cheap hint of [`RoomAuthority::may_open`]) and only while the last
    /// [`PAIRED_SLOT_RESERVE`] slots stay free. An endpoint has one slot, whatever it is.
    async fn open_slot(
        self: &Arc<Self>,
        total: usize,
        frame: &InboundFrame,
        now: i64,
        tasks: &mut JoinSet<()>,
    ) -> Option<Slot> {
        if total >= MAX_PEER_WORKERS {
            tracing::warn!(
                peer = %frame.peer_id,
                "peer frame refused: too many peers are already being serviced"
            );
            return None;
        }
        let scope = if self.dialable(&frame.peer_id).await {
            SlotScope::Paired
        } else {
            let door = self
                .rooms
                .get()
                .filter(|_| frame.envelope.header.kind == MessageKind::Room);
            let Some(door) = door else {
                tracing::warn!(
                    peer = %frame.peer_id,
                    "peer frame refused before a worker slot was created: not admitted"
                );
                return None;
            };
            if total >= MAX_PEER_WORKERS - PAIRED_SLOT_RESERVE {
                tracing::warn!(
                    peer = %frame.peer_id,
                    "room frame refused: the slots kept free for paired peers are all that is left"
                );
                return None;
            }
            // Answered from the hint as it is; a stale one is rebuilt on a blocking thread this
            // loop does not wait for. Until the hint knows the peer the frame is refused.
            self.refresh_member_hint(door);
            if !door.authority.may_open(&frame.peer_id) {
                tracing::warn!(
                    peer = %frame.peer_id,
                    "room frame refused before a worker slot was created: not a room member"
                );
                return None;
            }
            SlotScope::Room
        };
        let depth = match scope {
            SlotScope::Paired => PEER_QUEUE_DEPTH,
            SlotScope::Room => ROOM_QUEUE_DEPTH,
        };
        let (sender, receiver) = mpsc::channel(depth);
        tasks.spawn(peer_worker(Arc::clone(self), receiver));
        Some(Slot {
            sender,
            scope,
            window: RateWindow::new(now),
        })
    }

    /// Whether the room authority takes `peer` for a current member of a room of this host,
    /// asking for a rebuild of its hint first when it is due. Never waits for the rebuild.
    fn room_member(self: &Arc<Self>, peer: &PeerId) -> bool {
        let Some(door) = self.rooms.get() else {
            return false;
        };
        self.refresh_member_hint(door);
        door.authority.may_open(peer)
    }

    /// Rebuild the authority's member hint on a blocking thread, if it is due and no rebuild
    /// is running. The dispatch loop never reads a room and never waits for this.
    fn refresh_member_hint(self: &Arc<Self>, door: &RoomFrontDoor) {
        use std::sync::atomic::Ordering;
        if !door.authority.members_stale() || self.hint_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let authority = Arc::clone(&door.authority);
        let ingress = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            authority.refresh_members();
            ingress.hint_refreshing.store(false, Ordering::Release);
        });
    }

    /// Report suppressed refusal volume to the log. ⛔ Never to the journal.
    async fn log_refusal_summary(&self) {
        if let Some(summary) = self.quota.lock().await.take_summary() {
            tracing::info!(
                suppressed = summary.suppressed,
                forgotten_sources = summary.forgotten_sources,
                tracked_sources = summary.tracked_sources,
                "peer refusals were rate-bounded; the suppressed repeats are counted here only"
            );
        }
    }

    /// Whether the operator's allowlist admits this identity **right now**.
    ///
    /// ⛔ Not a substitute for `admit_frame`'s own read: this one decides
    /// whether a *slot* may be created, and the per-frame read decides whether
    /// a *frame* is admitted. Collapsing the two would make a revocation take
    /// effect only for peers that had no worker yet.
    async fn dialable(&self, peer: &PeerId) -> bool {
        let workspace = self.workspace.clone();
        let presented = peer.clone();
        // Blocking file I/O, off the async worker thread — the same discipline
        // `admit_frame` uses for the same read.
        matches!(
            tokio::task::spawn_blocking(move || peer_authority::admission(&workspace, &presented))
                .await,
            Ok(PeerDialVerdict::Admit)
        )
    }

    async fn next_frame(&self) -> Option<InboundFrame> {
        self.inbound.lock().await.recv().await
    }

    /// Admit one frame, answer its sender, and record the refusal this layer owns.
    ///
    /// Ordering is the contract, in this order and no other:
    ///
    /// 1. decide,
    /// 2. append the receiver's own durable row for an admission refusal,
    /// 3. **then** answer the sender.
    ///
    /// The sender's row and this one are independent records of one event, which
    /// is exactly what a two-host capture cross-checks — so the durable side must
    /// not depend on the remote hearing about it.
    async fn process_frame(&self, mut frame: InboundFrame) -> Result<u64, PeerIngressError> {
        let responder = frame.responder.take();
        let peer_id = frame.peer_id.clone();
        let correlation = frame.envelope.header.correlation_id.clone();
        let outcome = self.admit_frame(frame).await;

        // A sender this host owes no word to hears nothing: the responder is dropped unanswered.
        if matches!(outcome, Err(PeerIngressError::Silent)) {
            drop(responder);
            return outcome.map(|admitted| admitted.sequence);
        }

        if let Err(error) = &outcome {
            if let Some(detail) = admission_refusal_detail(error) {
                self.journal_refusal(&peer_id, detail, &correlation).await;
            }
        }
        if let Some(responder) = responder {
            responder.answer(self.verdict_for(&peer_id, &outcome).await);
        }
        outcome.map(|admitted| admitted.sequence)
    }

    /// The reply this receiver hands back for one outcome.
    ///
    /// ⛔ It is a `FrameReply` — a type with no path to carry: a receiver
    /// observes nothing about how the sender's bytes reached it, and this value
    /// is encoded onto the wire, where no path field exists. The path claim
    /// belongs to the sender, minted beside the answer it received.
    async fn verdict_for(
        &self,
        peer: &PeerId,
        outcome: &Result<Admitted, PeerIngressError>,
    ) -> FrameReply {
        let error = match outcome {
            Ok(admitted) => {
                return match &admitted.answer {
                    Some(answer) => FrameReply::accepted().with_answer(answer.clone()),
                    None => FrameReply::accepted(),
                };
            }
            Err(PeerIngressError::Conversation(reply)) => return reply.clone(),
            Err(error) => error,
        };
        let refusal = refusal_class(error);
        let reply = FrameReply::refused(refusal);
        if refusal == FrameRefusal::FeedPositionMismatch {
            // The whole point of the acknowledged frame: tell the sender the
            // position this window will accept, so it never has to remember one.
            let expected = self.replay.lock().await.expected_position(peer);
            reply.with_expected(expected)
        } else {
            reply
        }
    }

    /// Append the durable refusal row, within the quota.
    async fn journal_refusal(&self, peer: &PeerId, detail: String, correlation: &CorrelationId) {
        let admitted = {
            let mut quota = self.quota.lock().await;
            quota.admit(peer, (self.now)())
        };
        if admitted != RefusalRecordVerdict::Journal {
            return;
        }
        if let Err(error) = self
            .recorder
            .record_transport_refusal(TransportRefusalRecord {
                peer: peer.clone(),
                detail,
                correlation_id: Some(correlation.clone()),
            })
            .await
        {
            // ⛔ Not fatal, and deliberately so: suppressing the refusal because
            // it could not be journaled would turn a refusal into an admission.
            tracing::error!(
                %error,
                peer = %peer,
                "a peer admission refusal could not be journaled; the frame is still refused"
            );
        }
    }

    async fn admit_frame(&self, frame: InboundFrame) -> Result<Admitted, PeerIngressError> {
        // Re-read per frame so a removal takes effect on an already-open
        // connection (AC5). The read is blocking file I/O and must not run on
        // the async worker thread.
        let workspace = self.workspace.clone();
        let presented = frame.peer_id.clone();
        let verdict =
            tokio::task::spawn_blocking(move || peer_authority::admission(&workspace, &presented))
                .await
                .map_err(|error| PeerTransportError::Shutdown(error.to_string()))?;

        // A room frame goes to the room dispatcher before the generic translator, and it is
        // judged by its own rules: pairing is one input, not the gate (AD-2803). With no room
        // host bound it falls through, and is refused as any other kind this ingress does not
        // carry.
        //
        // Pairing is not the only standing: a sender that is not paired is a room sender only
        // while rooms are on and it is a current member of a room of this host. Anyone else —
        // rooms off, a revoked or unknown key — meets the allowlist refusal below, with its
        // answer, its durable row and its replay window exactly as for any other kind.
        if frame.envelope.header.kind == MessageKind::Room
            && let Some(door) = self.rooms.get()
        {
            let paired = matches!(verdict, PeerDialVerdict::Admit);
            if paired || door.authority.may_open(&frame.peer_id) {
                return self.admit_room(door, frame, paired).await;
            }
        }

        // A share frame goes to the guest-link door, and only from a paired peer: pairing is
        // the first of the door's inputs, never a room-style standing of its own. A sender
        // that is not paired meets the allowlist refusal below.
        if frame.envelope.header.kind == MessageKind::Share
            && let Some(door) = self.shares.get()
            && matches!(verdict, PeerDialVerdict::Admit)
        {
            return self.admit_share(door, frame).await;
        }

        // A status frame goes to the roster-status door, and only from a paired peer, like a
        // share frame: a sender that is not paired meets the allowlist refusal below.
        if frame.envelope.header.kind == MessageKind::Status
            && let Some(door) = self.status.get()
            && matches!(verdict, PeerDialVerdict::Admit)
        {
            return self.admit_status(door, frame).await;
        }

        match verdict {
            PeerDialVerdict::Admit => {}
            PeerDialVerdict::Refuse(reason) => return Err(refusal_error(reason).into()),
        }

        if frame.envelope.signer.peer_id != frame.peer_id {
            return Err(PeerTransportError::SignatureInvalid(
                "envelope signer does not match the transport endpoint".to_owned(),
            )
            .into());
        }

        // Subscribe before delivering: a settlement published while nobody is
        // listening would strand the reservation this frame may have to park.
        let settlements = self.handler.subscribe_settlements();
        let correlation = frame.envelope.header.correlation_id.0.clone();

        let reservation = {
            let mut replay = self.replay.lock().await;
            verify_envelope_reserved(&frame.envelope, (self.now)(), &mut replay)
                .map_err(verification_error)?
        };
        let sequence = frame.envelope.header.sequence;

        // A conversation frame goes to its own front door when one is bound. With
        // none bound it falls through to the message handler, which refuses it
        // before any effect.
        if frame.envelope.header.kind == MessageKind::Conversation
            && let Some(wire) = self.conversation.get()
        {
            return self.admit_conversation(wire, frame, reservation).await;
        }

        match self
            .handler
            .handle_verified_peer_frame(frame.envelope, frame.peer_id)
            .await
        {
            Ok(()) => {
                let committed = self.replay.lock().await.commit(reservation);
                debug_assert!(committed, "owned replay reservation must still be pending");
                Ok(Admitted {
                    sequence,
                    answer: None,
                })
            }
            Err(error) if settles_later(&error) => {
                // The wait expired but the recipient may already have taken the
                // message and the worker can still succeed. Committing would
                // discard a frame that was never ingested; rolling back would
                // let the same signed frame be delivered twice. Park the
                // reservation instead — this peer's next frame is refused as
                // pending until the worker's own outcome resolves it.
                self.spawn_settlement_resolver(correlation, reservation, settlements);
                Err(PeerIngressError::Delivery(error))
            }
            Err(error) => {
                let rolled_back = self.replay.lock().await.rollback(&reservation);
                debug_assert!(
                    rolled_back,
                    "a frame refused before ingest must release its own replay reservation"
                );
                Err(PeerIngressError::Delivery(error))
            }
        }
    }

    /// Admit one frame of `MessageKind::Room` (AD-2803), in this order and no other: the
    /// envelope signature and that its signer is the connection's endpoint, the replay window,
    /// the strict decode with the signed destination, the live switch, then the authority's
    /// judgment on fresh state. The permit goes to the room operations once.
    ///
    /// Once the envelope is verified its feed position is spent whatever the room says: the
    /// sender hears the room's answer (an accepted frame or a refusal class) as the frame's
    /// answer, and chains its next frame after this one. A paired sender is told when rooms are
    /// off; a sender that is not paired is told nothing, so it cannot learn this host's
    /// switch or its rooms.
    async fn admit_room(
        &self,
        door: &RoomFrontDoor,
        frame: InboundFrame,
        paired: bool,
    ) -> Result<Admitted, PeerIngressError> {
        if frame.envelope.signer.peer_id != frame.peer_id {
            return Err(PeerTransportError::SignatureInvalid(
                "envelope signer does not match the transport endpoint".to_owned(),
            )
            .into());
        }
        let reservation = {
            let mut replay = self.replay.lock().await;
            verify_envelope_reserved(&frame.envelope, (self.now)(), &mut replay)
                .map_err(verification_error)?
        };
        let sequence = frame.envelope.header.sequence;
        let hop = VerifiedHop::new(frame.envelope);
        let reply = self.room_reply(door, hop, paired).await;
        let committed = self.replay.lock().await.commit(reservation);
        debug_assert!(committed, "owned replay reservation must still be pending");
        match reply {
            Some(reply) => Ok(Admitted {
                sequence,
                answer: Some(reply.to_answer()),
            }),
            None => Err(PeerIngressError::Silent),
        }
    }

    /// Admit one frame of `MessageKind::Share` from a paired peer, in this order and no other:
    /// the envelope signature and that its signer is the connection's endpoint, the replay
    /// window, the strict decode with the signed destination, the live switch, then the door's
    /// judgment on fresh state.
    ///
    /// Once the envelope is verified its feed position is spent whatever the door says: the
    /// sender hears the door's answer (`ok` or a refusal word) as the frame's answer, and
    /// chains its next frame after this one.
    async fn admit_share(
        &self,
        door: &ShareFrontDoor,
        frame: InboundFrame,
    ) -> Result<Admitted, PeerIngressError> {
        if frame.envelope.signer.peer_id != frame.peer_id {
            return Err(PeerTransportError::SignatureInvalid(
                "envelope signer does not match the transport endpoint".to_owned(),
            )
            .into());
        }
        let reservation = {
            let mut replay = self.replay.lock().await;
            verify_envelope_reserved(&frame.envelope, (self.now)(), &mut replay)
                .map_err(verification_error)?
        };
        let sequence = frame.envelope.header.sequence;
        let reply = match read_share(&frame.envelope, &door.local) {
            Err(refusal) => ShareReply::Refused(refusal),
            Ok(_) if !door.door.enabled().await => ShareReply::Refused(ShareRefusal::Off),
            Ok(read) => door.door.handle(&frame.peer_id, read).await,
        };
        let committed = self.replay.lock().await.commit(reservation);
        debug_assert!(committed, "owned replay reservation must still be pending");
        Ok(Admitted {
            sequence,
            answer: Some(reply.token()),
        })
    }

    /// Admit one frame of `MessageKind::Status` from a paired peer, in this order and no other:
    /// the envelope signature and that its signer is the connection's endpoint, the replay
    /// window, the strict decode with the signed destination, the live switch, then the door's
    /// judgment on fresh state. As for a share frame, the feed position is spent once the
    /// envelope is verified, whatever the door says; the sender hears the door's answer.
    async fn admit_status(
        &self,
        door: &StatusFrontDoor,
        frame: InboundFrame,
    ) -> Result<Admitted, PeerIngressError> {
        if frame.envelope.signer.peer_id != frame.peer_id {
            return Err(PeerTransportError::SignatureInvalid(
                "envelope signer does not match the transport endpoint".to_owned(),
            )
            .into());
        }
        let reservation = {
            let mut replay = self.replay.lock().await;
            verify_envelope_reserved(&frame.envelope, (self.now)(), &mut replay)
                .map_err(verification_error)?
        };
        let sequence = frame.envelope.header.sequence;
        let reply = match read_status(&frame.envelope, &door.local) {
            Err(refusal) => StatusReply::Refused(refusal),
            Ok(_) if !door.door.enabled().await => StatusReply::Refused(StatusRefusal::Off),
            Ok(read) => door.door.handle(&frame.peer_id, read).await,
        };
        let committed = self.replay.lock().await.commit(reservation);
        debug_assert!(committed, "owned replay reservation must still be pending");
        Ok(Admitted {
            sequence,
            answer: Some(reply.token()),
        })
    }

    /// The room's answer to one verified frame, or `None` when the sender is owed none.
    async fn room_reply(
        &self,
        door: &RoomFrontDoor,
        hop: VerifiedHop,
        paired: bool,
    ) -> Option<RoomReply> {
        let decoded = decode_link(&hop, &door.local);
        let enabled = door.authority.enabled();
        let request = match decoded {
            Ok(request) => request,
            Err(error) => {
                // An invite from a paired peer to a room this build cannot serve is refused
                // here, and the operator is told it exists: nothing of it is decoded.
                if enabled
                    && paired
                    && error == LinkError::UnsupportedVersion
                    && let Some(newer) = newer_invite(&hop, &door.local)
                {
                    door.ops
                        .newer_invite(hop.signer().clone(), newer.room, newer.version)
                        .await;
                }
                return (enabled || paired).then(|| RoomReply::Refused(error.refusal()));
            }
        };
        if !enabled {
            return paired.then_some(RoomReply::Refused(LinkRefusal::RoomsOff));
        }
        let authority = Arc::clone(&door.authority);
        let judged = tokio::task::spawn_blocking(move || {
            let verdict = authority.authorize(&hop, &request);
            (verdict, request)
        })
        .await;
        let (verdict, request) = match judged {
            Ok(judged) => judged,
            Err(error) => {
                tracing::error!(%error, "shared room: the admission check did not finish");
                return Some(RoomReply::Refused(LinkRefusal::NotAuthorized));
            }
        };
        let permit = match verdict {
            Ok(permit) => permit,
            // The switch went off after it was read above: only a paired sender is told.
            Err(LinkRefusal::RoomsOff) if !paired => return None,
            Err(refusal) => return Some(RoomReply::Refused(refusal)),
        };
        // Pairing alone gives no room access; it is the one thing a bootstrap needs besides
        // the invite it names. A key that is only introduced never holds one.
        if matches!(permit.scope, PermitScope::Bootstrap(_)) && !paired {
            return Some(RoomReply::Refused(LinkRefusal::NotMember));
        }
        Some(door.ops.handle(permit, request).await)
    }

    /// Resolve a parked reservation from the delivery worker's real outcome.
    fn spawn_settlement_resolver(
        &self,
        correlation: String,
        reservation: ReplayReservation,
        mut settlements: broadcast::Receiver<FrameSettlement>,
    ) {
        let replay = Arc::clone(&self.replay);
        tokio::spawn(async move {
            let accepted = loop {
                match settlements.recv().await {
                    Ok(settlement) if settlement.correlation_id == correlation => {
                        break Some(settlement.accepted);
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::error!(
                            correlation,
                            missed,
                            "peer frame settlements were dropped; a replay reservation may stay parked"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break None,
                }
            };

            match accepted {
                Some(true) => {
                    replay.lock().await.commit(reservation);
                }
                Some(false) => {
                    replay.lock().await.rollback(&reservation);
                }
                None => tracing::warn!(
                    correlation,
                    "the delivery front door closed before this frame settled; \
                     its replay reservation stays parked"
                ),
            }
        });
    }
}

async fn peer_worker(ingress: Arc<IrohPeerIngress>, mut frames: mpsc::Receiver<InboundFrame>) {
    while let Some(frame) = frames.recv().await {
        if let Err(error) = ingress.process_frame(frame).await {
            tracing::warn!(error = %error, "peer frame refused");
        }
    }
}

/// An outcome that says nothing about whether the recipient took the message.
fn settles_later(error: &PeerDeliveryError) -> bool {
    matches!(
        error,
        PeerDeliveryError::IngestTimeout | PeerDeliveryError::IngestChannelClosed
    )
}

/// Keep a feed-position refusal distinguishable from a forged one: a replayed
/// frame carries a valid signature, and the operator action is not the same.
fn verification_error(error: VerifyError) -> PeerTransportError {
    match error {
        VerifyError::Replay { .. }
        | VerifyError::ReplayPending { .. }
        | VerifyError::NonceReplay { .. }
        | VerifyError::FeedForkOrGap { .. } => {
            PeerTransportError::ReplayRejected(error.to_string())
        }
        VerifyError::Expired { .. } => PeerTransportError::FrameExpired(error.to_string()),
        other => PeerTransportError::SignatureInvalid(other.to_string()),
    }
}

/// The class this receiver names to the sender.
///
/// Classes, never prose: the sender renders its own sentence, so nothing this
/// host writes here can end up quoted verbatim in a remote operator's terminal.
fn refusal_class(error: &PeerIngressError) -> FrameRefusal {
    match error {
        PeerIngressError::Conversation(reply) => match reply.outcome {
            FrameOutcome::Refused(class) => class,
            _ => FrameRefusal::Unavailable,
        },
        // Never answered: `process_frame` drops the responder before a verdict is made.
        PeerIngressError::Silent => FrameRefusal::Unavailable,
        PeerIngressError::Transport(error) => match error {
            PeerTransportError::AllowlistAbsent
            | PeerTransportError::AllowlistEmpty
            | PeerTransportError::AllowlistMalformed(_)
            | PeerTransportError::PeerUnpinned(_)
            | PeerTransportError::PeerUnlisted(_) => FrameRefusal::NotAdmitted,
            PeerTransportError::SignatureInvalid(_) => FrameRefusal::SignatureInvalid,
            PeerTransportError::ReplayRejected(_) => FrameRefusal::FeedPositionMismatch,
            PeerTransportError::FrameExpired(_) => FrameRefusal::Expired,
            _ => FrameRefusal::Unavailable,
        },
        PeerIngressError::Delivery(error) => match error {
            PeerDeliveryError::InvalidKind
            | PeerDeliveryError::ConversationNotBound
            | PeerDeliveryError::InvalidBody
            | PeerDeliveryError::BodyTooLarge
            | PeerDeliveryError::IdentifierTooLong
            | PeerDeliveryError::DuplicateCorrelation(_) => FrameRefusal::Malformed,
            PeerDeliveryError::PeerBindingMismatch => FrameRefusal::SignatureInvalid,
            PeerDeliveryError::Declined => FrameRefusal::Declined,
            _ => FrameRefusal::Unavailable,
        },
    }
}

/// The durable detail for a refusal **this layer owns**, or `None` when the
/// refusal belongs to a layer that journals its own.
///
/// The delivery front door already journals acceptance and consent refusals, so
/// only the transport-allowlist arm is missing — and it is the one `peer revoke`
/// needs. ⛔ The detail never implies the envelope was signature-checked: at this
/// point it was not. What is known is that QUIC bound the connection to the key
/// the row names, and that is all the row says.
fn admission_refusal_detail(error: &PeerIngressError) -> Option<String> {
    let PeerIngressError::Transport(error) = error else {
        return None;
    };
    let reason = match error {
        PeerTransportError::AllowlistAbsent => "no peer allowlist on this host",
        PeerTransportError::AllowlistEmpty => "the peer allowlist admits nobody",
        PeerTransportError::AllowlistMalformed(_) => "the peer allowlist did not parse",
        PeerTransportError::PeerUnpinned(_) => "the matching entry has no pinned key",
        PeerTransportError::PeerUnlisted(_) => "this key is not in the peer allowlist",
        _ => return None,
    };
    Some(format!(
        "transport admission refused a frame from the connected key: {reason}"
    ))
}

fn refusal_error(reason: PeerDialRefusal) -> PeerTransportError {
    match reason {
        PeerDialRefusal::ConfigAbsent => PeerTransportError::AllowlistAbsent,
        PeerDialRefusal::EmptyAllowlist => PeerTransportError::AllowlistEmpty,
        PeerDialRefusal::MalformedConfig { reason } => {
            PeerTransportError::AllowlistMalformed(reason)
        }
        PeerDialRefusal::MissingPinnedKey { peer } => PeerTransportError::PeerUnpinned(peer),
        PeerDialRefusal::NotAllowlisted { peer_id } => PeerTransportError::PeerUnlisted(peer_id),
    }
}

/// The receiver-side probe decision: the **same** per-frame pin check an ordinary
/// frame gets (the roster is re-read on every probe, so a revoked peer is refused
/// on a warm connection) **or** a live probe-only pairing grant naming the peer
/// (the pending state of a pairing: it admits a probe and no frame), then a cap of
/// [`PROBES_PER_PEER_PER_SECOND`](super::probe::PROBES_PER_PEER_PER_SECOND)
/// answers per peer per second.
///
/// Only an admitted peer ever gets a rate entry, so the table is bounded by the
/// roster, and a stranger can neither grow it nor spend an admitted peer's budget.
pub struct WorkspaceProbeGate {
    workspace: PathBuf,
    windows: parking_lot::Mutex<HashMap<PeerId, (std::time::Instant, u32)>>,
    /// Probes evaluated by the whole responder, charged **before** any roster read.
    global: parking_lot::Mutex<super::probe::Budget>,
}

impl WorkspaceProbeGate {
    /// A gate over `workspace`'s `.rustain/p2p.json`.
    #[must_use]
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            windows: parking_lot::Mutex::new(HashMap::new()),
            global: parking_lot::Mutex::new(super::probe::Budget::default()),
        }
    }

    fn within_rate(&self, peer: &PeerId) -> bool {
        let mut windows = self.windows.lock();
        let now = std::time::Instant::now();
        windows.retain(|_, (started, _)| now.duration_since(*started) < Duration::from_secs(60));
        let slot = windows.entry(peer.clone()).or_insert((now, 0));
        if now.duration_since(slot.0) >= Duration::from_secs(1) {
            *slot = (now, 0);
        }
        if slot.1 >= super::probe::PROBES_PER_PEER_PER_SECOND {
            return false;
        }
        slot.1 += 1;
        true
    }
}

#[async_trait::async_trait]
impl super::probe::ProbeGate for WorkspaceProbeGate {
    async fn admit(&self, peer: &PeerId) -> super::probe::ProbeAdmission {
        // Work is bounded before the disk is touched, whoever is asking: an unpinned
        // identity is never charged to a peer's own rate, so the responder's total is
        // what limits roster reads.
        if !self.global.lock().charge(
            std::time::Instant::now(),
            super::probe::PROBES_GLOBAL_PER_SECOND,
        ) {
            return super::probe::ProbeAdmission::Shed;
        }
        let workspace = self.workspace.clone();
        let presented = peer.clone();
        // Blocking file I/O off the async worker thread, as `admit_frame` does.
        let verdict = tokio::task::spawn_blocking(move || {
            // The ordinary pin check, or (and only for a probe) a live probe-only
            // pairing grant that names this peer: the pending state of a pairing
            // that has not yet been proven. Ordinary frames never read it.
            matches!(
                peer_authority::admission(&workspace, &presented),
                PeerDialVerdict::Admit
            ) || peer_authority::proving_peer(&workspace, &presented)
        })
        .await;
        match verdict {
            Ok(true) if self.within_rate(peer) => super::probe::ProbeAdmission::Admit,
            Ok(true) => super::probe::ProbeAdmission::Busy,
            _ => super::probe::ProbeAdmission::NotAdmitted,
        }
    }
}

#[derive(Debug, Error)]
pub enum PeerIngressError {
    #[error(transparent)]
    Transport(#[from] PeerTransportError),
    #[error(transparent)]
    Delivery(#[from] PeerDeliveryError),
    /// The conversation front door did not take the frame; its own reply (class
    /// and, for a typed decline, the receiver's proof) is what the sender hears.
    #[error("the conversation front door did not take the frame")]
    Conversation(FrameReply),
    /// A room frame from a sender this host owes no answer.
    #[error("a room frame from a sender that is owed no answer")]
    Silent,
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::adapters::iroh::probe::{ProbeAdmission, ProbeGate};
    use crate::adapters::peer_authority::raw::p2p_config::{
        pin_peer_in_workspace_config, remove_peer_from_workspace_config,
    };
    use crate::domain::models::{PeerTicket, PinnedKey};

    fn key(seed: u8) -> PinnedKey {
        PeerTicket::mint(
            &ed25519_dalek::SigningKey::from_bytes(&[seed; 32]),
            Vec::new(),
            i64::MAX,
            None,
        )
        .expect("ticket")
        .offered_key
    }

    fn peer(seed: u8) -> PeerId {
        key(seed).peer_id().expect("peer id")
    }

    struct Fixture {
        dir: tempfile::TempDir,
        gate: WorkspaceProbeGate,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("dir");
        pin_peer_in_workspace_config(
            &crate::infrastructure::paths::workspace_p2p_config_path(dir.path()),
            "srv",
            &key(3),
        )
        .expect("pin");
        let gate = WorkspaceProbeGate::new(dir.path().to_path_buf());
        Fixture { dir, gate }
    }

    #[tokio::test]
    async fn a_pinned_peer_is_answered_and_a_stranger_is_not() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let f = fixture();
            assert_eq!(f.gate.admit(&peer(3)).await, ProbeAdmission::Admit);
            assert_eq!(f.gate.admit(&peer(9)).await, ProbeAdmission::NotAdmitted);
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// The same per-frame pin check as an ordinary frame: read again on every
    /// probe, so a revoke takes effect on a connection that is already warm.
    #[tokio::test]
    async fn a_revoke_between_two_probes_refuses_the_second() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let f = fixture();
            assert_eq!(f.gate.admit(&peer(3)).await, ProbeAdmission::Admit);
            remove_peer_from_workspace_config(
                &crate::infrastructure::paths::workspace_p2p_config_path(f.dir.path()),
                "srv",
            )
            .expect("revoke");
            assert_eq!(f.gate.admit(&peer(3)).await, ProbeAdmission::NotAdmitted);
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn an_admitted_peer_gets_four_answers_a_second_and_a_stranger_spends_none_of_them() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let f = fixture();
            for _ in 0..200 {
                assert_eq!(f.gate.admit(&peer(9)).await, ProbeAdmission::NotAdmitted);
            }
            let answers = [
                f.gate.admit(&peer(3)).await,
                f.gate.admit(&peer(3)).await,
                f.gate.admit(&peer(3)).await,
                f.gate.admit(&peer(3)).await,
                f.gate.admit(&peer(3)).await,
            ];
            assert_eq!(answers[..4], [ProbeAdmission::Admit; 4]);
            assert_eq!(answers[4], ProbeAdmission::Busy);
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert_eq!(f.gate.admit(&peer(3)).await, ProbeAdmission::Admit);
            assert!(
                f.gate.windows.lock().len() <= 1,
                "only the admitted peer ever has a rate entry"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// RR-262-32: a peer whose pairing is only probe-only is answered a probe and
    /// nothing else; the same key is refused by the ordinary admission every frame
    /// gets. It stops being answered when the grant ends.
    #[tokio::test]
    async fn a_probe_only_pairing_grant_is_answered_a_probe_but_admits_no_frame() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let dir = tempfile::tempdir().expect("dir");
            let gate = WorkspaceProbeGate::new(dir.path().to_path_buf());
            let journal = crate::adapters::peer_authority::PairJournal::for_workspace(dir.path());
            let ceremony = crate::domain::services::pairing::Hex([1_u8; 16]);
            let remote = crate::domain::services::pairing::Hex(
                ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                    .verifying_key()
                    .to_bytes(),
            );
            journal
                .begin_pending_routed(ceremony, "srv", remote, None)
                .expect("pending");
            assert_eq!(
                gate.admit(&peer(7)).await,
                ProbeAdmission::NotAdmitted,
                "pending"
            );
            journal
                .begin_proving(&ceremony)
                .expect("proving")
                .expect("roster accepts");
            assert_eq!(gate.admit(&peer(7)).await, ProbeAdmission::Admit);
            assert_ne!(
                peer_authority::admission(dir.path(), &peer(7)),
                PeerDialVerdict::Admit,
                "ordinary frame admission refuses the very same peer"
            );
            assert_eq!(gate.admit(&peer(8)).await, ProbeAdmission::NotAdmitted);
            journal.cancel(&ceremony).expect("end");
            assert_eq!(gate.admit(&peer(7)).await, ProbeAdmission::NotAdmitted);
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn no_roster_admits_nobody() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let dir = tempfile::tempdir().expect("dir");
            let gate = WorkspaceProbeGate::new(dir.path().to_path_buf());
            assert_eq!(gate.admit(&peer(3)).await, ProbeAdmission::NotAdmitted);
        })
        .await
        .expect("the test must finish in bounded time");
    }
}

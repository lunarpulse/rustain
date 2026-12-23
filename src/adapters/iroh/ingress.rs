use std::collections::HashMap;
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
    VerifiedPeerFrameHandler, VerifyError, verify_envelope_reserved,
};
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
const MAX_PEER_WORKERS: usize = 64;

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
        }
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
    /// an open consent card; the decision settles on its own as late evidence).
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
            Settle::Pending => {
                let committed = self.replay.lock().await.commit(reservation);
                debug_assert!(committed, "owned replay reservation must still be pending");
                Err(PeerIngressError::Conversation(reply))
            }
        }
    }

    /// Dispatch accepted frames to per-peer workers until shutdown or close.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) -> Result<(), PeerIngressError> {
        let mut workers: HashMap<PeerId, mpsc::Sender<InboundFrame>> = HashMap::new();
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
            // before deciding whether the cap has been reached.
            workers.retain(|_, sender| !sender.is_closed());

            let sender = match workers.get(&frame.peer_id) {
                Some(sender) => sender.clone(),
                None => {
                    if workers.len() >= MAX_PEER_WORKERS {
                        tracing::warn!(
                            peer = %frame.peer_id,
                            "peer frame refused: too many peers are already being serviced"
                        );
                        continue;
                    }
                    // ⚑ DF-18-4d-PREADMISSION-WORKER-SLOTS, closed here. A
                    // worker used to be minted **before** `admit_frame` read the
                    // allowlist, so sixty-four unadmitted stranger keys could
                    // pin every slot and lock out every peer the operator
                    // actually pinned — a denial of service that needs no
                    // signature and no admission. The allowlist is consulted
                    // before a slot is *created*, ⛔ never instead of the
                    // per-frame check in `admit_frame`: that one stays, because
                    // a revocation must take effect on an already-open
                    // connection (AC5, 18.4b), and a slot that exists is not a
                    // frame that was admitted.
                    if !self.dialable(&frame.peer_id).await {
                        tracing::warn!(
                            peer = %frame.peer_id,
                            "peer frame refused before a worker slot was created: not admitted"
                        );
                        continue;
                    }
                    let (sender, receiver) = mpsc::channel(PEER_QUEUE_DEPTH);
                    tasks.spawn(peer_worker(Arc::clone(&self), receiver));
                    workers.insert(frame.peer_id.clone(), sender.clone());
                    sender
                }
            };

            if let Err(error) = sender.try_send(frame) {
                tracing::warn!(error = %error, "peer frame refused: peer queue is full");
            }
        }

        // Dropping the senders lets each worker finish the frame it holds and
        // drain what it already accepted, rather than losing it mid-delivery.
        drop(workers);
        while tasks.join_next().await.is_some() {}
        self.log_refusal_summary().await;
        Ok(())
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

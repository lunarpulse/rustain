//! The paired conversation on the wire (Story 26.3, slice 3; ADR-26-3-01 §§2, 5).
//!
//! Three signed frames of `MessageKind::Conversation` ride the existing RAP
//! envelope and the one authenticated iroh stream a frame already uses:
//!
//! * **hello**: content-free; the receiver answers with its session
//!   incarnation (§2). The sender obtains it fresh before every submission.
//! * **content**: one message. The signature covers the intended receiver, both
//!   incarnations, thread, message id, typed intent (and a reply's parent),
//!   delivery mode and text, so a replay into another session or a retargeted
//!   copy fails verification or the incarnation check before any effect.
//! * **receipt**: body-free, receiver to sender, for evidence that settles after
//!   the immediate verdict (a consent card answered late, provider admission, a
//!   matched answer).
//!
//! The immediate verdict of a content frame carries the receiver's own receipt in
//! the transport's `answer` slot. What the sender may *conclude* from a verdict
//! is decided in exactly one place, [`proof_from_verdict`]: a definite decline is
//! `refused`; a negative frame without that proof, an unanswered frame, a replay
//! refusal and `Unavailable` are all `unknown(last_confirmed)` and are never
//! resent (ADR §5). `not sent` is reserved for failures that happen before the
//! first possible write.
//!
//! Nothing in this module enables remote effects: a host without a bound
//! [`ConversationHost`] refuses every conversation frame, and the daemon composes
//! none until slice 6.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, oneshot};

use super::wire::{AgentSigner, entry_hash};
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, AttemptId, AttemptRecord, ConversationItem, Cursor, DeliveryIntent,
    DeliveryMode, DeliveryReceipt, DestinationBinding, GrantId, ItemParts, LastConfirmed,
    LocalAuthor, LocalPrincipal, MessageId, NotSentReason, Origin, Principal, ReadHandle,
    RefusalReason, SendHandle, SessionIncarnation, ThreadId, WatchResult,
};
use crate::domain::models::{
    AgentEnvelope, AgentId, CorrelationId, FeedPosition, FrameOutcome, FrameRefusal, FrameReply,
    FrameVerdict, MAX_FRAME_ANSWER_BYTES, MessageKind, PeerId,
};
use crate::domain::ports::conversation_delivery::{
    AttemptStore, AttemptUpdate, ConversationDelivery, SubmitError,
};
use crate::domain::ports::{PeerTransport, PeerTransportError};

/// The one wire version. An unknown version is refused, never guessed at.
pub const WIRE_VERSION: u32 = 1;
/// Signed validity of one conversation frame, in wall milliseconds.
pub const FRAME_TTL_MS: i64 = 60_000;
/// How long late authenticated evidence for one attempt is still attributed to it.
pub const OBSERVE_HORIZON_MS: u64 = 300_000;
/// Attempts this process keeps observable; a live uncertainty is never evicted
/// before its observation horizon.
const MAX_TRACKED: usize = 256;
/// Content frames of one peer being decided at once (an open consent card included).
/// Past this the frame is refused as unavailable before any card or mailbox effect.
const MAX_CONTENT_IN_FLIGHT_PER_PEER: usize = 4;
/// Longest the receiver spends sending one late receipt about a decision that settled after
/// its sender was told `unavailable`.
const LATE_RECEIPT_BOUND: Duration = Duration::from_secs(10);
/// Longest signed validity a receiver accepts: beyond it the frame is refused, never
/// accepted with a shorter local horizon than the sender signed.
const MAX_SIGNED_VALIDITY_MS: i64 = 2 * FRAME_TTL_MS;

const SENDER_SUFFIX: &str = "conversation";
const RECIPIENT_SUFFIX: &str = "conversation-peer";

// ---- frames ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloBody {
    pub v: u32,
    /// The receiving peer this hello is for.
    pub to: String,
}

/// The identity-bearing parts of an ask, enough for the asker to find it in its
/// own mailbox. Each side rebuilds the full handle from its own view of the
/// pairing; a handle is never copied across hosts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireParent {
    pub thread: ThreadId,
    pub message: MessageId,
    pub asker_incarnation: SessionIncarnation,
    pub addressee_incarnation: SessionIncarnation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireIntent {
    Ask { addressee: AskAddressee },
    Reply { parent: WireParent },
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentBody {
    pub v: u32,
    pub to: String,
    pub thread: ThreadId,
    pub message: MessageId,
    pub intent: WireIntent,
    pub mode: DeliveryMode,
    /// The sending session's incarnation.
    pub from_incarnation: SessionIncarnation,
    /// The receiving session's incarnation, as the receiver issued it.
    pub to_incarnation: SessionIncarnation,
    /// The receiver's qualified grant, as its offer named it. Signed with everything
    /// else: a frame bound to a grant that is no longer the receiver's current one
    /// (revoked, replaced by a re-pairing) is refused before any effect.
    pub grant: GrantId,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptBody {
    pub v: u32,
    pub to: String,
    pub thread: ThreadId,
    pub message: MessageId,
    /// The issuing (original receiving) session.
    pub from_incarnation: SessionIncarnation,
    /// The original sending session, echoed.
    pub to_incarnation: SessionIncarnation,
    /// The issuing receiver's grant the original content was bound to, echoed.
    pub grant: GrantId,
    pub receipt: DeliveryReceipt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Frame {
    Hello(HelloBody),
    Content(ContentBody),
    Receipt(ReceiptBody),
}

/// The receiver's application answer, carried in the verdict's `answer` slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Offer {
        v: u32,
        to: String,
        incarnation: SessionIncarnation,
        /// The receiver's current qualified grant: what the sender must bind to.
        grant: GrantId,
    },
    Verdict {
        v: u32,
        receipt: DeliveryReceipt,
    },
    /// Rides a negative `unavailable`: this exact content frame is parked on an open
    /// consent card. The frame was consumed (its feed position is committed), no
    /// receipt is promised, and the late outcome arrives as separately attributed
    /// evidence. It proves nothing about delivery: the sender's receipt is still
    /// `unknown(last_confirmed)`.
    Pending {
        v: u32,
    },
}

impl Answer {
    fn encode(&self) -> String {
        serde_json::to_string(self)
            .ok()
            .filter(|text| text.len() <= MAX_FRAME_ANSWER_BYTES)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

// ---- what a host provides --------------------------------------------------------------

/// A confirmed pairing as this endpoint sees it. The alias is the local roster's
/// label and the generation is this endpoint's own; neither is ever read from a
/// frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedPeer {
    pub alias: String,
    pub generation: u64,
    /// The exact grant (tuple and route revision) this decision qualified.
    pub grant: GrantId,
}

/// One verified content frame, in this receiver's own view.
#[derive(Clone, Debug)]
pub struct ContentArrival {
    pub peer: PeerId,
    pub paired: PairedPeer,
    pub intent: DeliveryIntent,
    pub thread: ThreadId,
    pub message: MessageId,
    pub mode: DeliveryMode,
    pub source_incarnation: SessionIncarnation,
    pub destination_incarnation: SessionIncarnation,
    /// The grant the sender signed the content for.
    pub grant: GrantId,
    pub body: String,
    /// How long the signed envelope was valid for when it arrived.
    pub valid_for_ms: u64,
    /// When it arrived. The receiver takes elapsed time off `valid_for_ms` at the
    /// instant it fixes the validity horizon, so no delay between the wire and the
    /// mailbox ever extends what the sender signed.
    pub arrived: std::time::Instant,
}

/// What the receiving host decided about one arrival.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArrivalVerdict {
    /// The mailbox queued or parked it. `answered` is set when an accepted reply
    /// consumed its parent ask (the asking side's own `answered`).
    Decided {
        receipt: DeliveryReceipt,
        answered: Option<(ThreadId, MessageId, MessageId)>,
    },
    /// A definite, no-effect decline authored by this host.
    Refused(RefusalReason),
    /// The arrival itself was malformed.
    Malformed,
    /// Nothing was decided and nothing is known (for example consent could not be
    /// obtained).
    Unavailable,
}

/// The conversation capability of one host. Absent by default: a host with none
/// bound refuses every conversation frame.
#[async_trait]
pub trait ConversationHost: Send + Sync {
    fn local(&self) -> LocalPrincipal;
    fn incarnation(&self) -> SessionIncarnation;
    /// The confirmed pairing with `peer`. `None` for a legacy or manually pinned
    /// peer, a pending or revoked pairing: those cannot hold a conversation.
    async fn paired(&self, peer: &PeerId) -> Option<PairedPeer>;
    /// Whether this host's own policy takes conversation content from `peer`.
    fn receives_from(&self, peer: &PeerId) -> bool;
    /// Whether this host's own policy lets its side send to `peer`.
    fn sends_to(&self, peer: &PeerId) -> bool;
    /// Whether this host's operator lets its *agent* (a model's tool call) send to
    /// `peer`: a separate, target-scoped permission, default off (ADR §1).
    fn agent_may_send(&self, peer: &PeerId) -> bool;
    async fn arrival(&self, arrival: ContentArrival) -> ArrivalVerdict;
    /// Register an ask this side sent so its typed reply can be matched, for
    /// `ttl_ms` on the host's own clock.
    fn register_ask(&self, handle: AskHandle, ttl_ms: u64) -> Result<(), RefusalReason>;
    /// The asker accepted our reply to `ask`: retire exactly that waiting marker.
    fn reply_accepted(&self, ask: &AskHandle);
    /// The pairing with `peer` was revoked (the 26.2 revoke event reached this
    /// session): pending work from or for that peer is refused now, and the
    /// generations seen so far can no longer deliver anything.
    async fn peer_revoked(&self, peer: &PeerId);
    /// Asks addressed to this side still waiting for a reply.
    fn reply_wanted(&self) -> Vec<(AskHandle, AskAddressee)>;
    fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult;
}

/// The validity left of a frame signed for `signed_ms` after `elapsed` has passed since
/// it arrived. Time spent before the decision starts is never given back.
#[must_use]
pub fn remaining_validity_ms(signed_ms: u64, elapsed: Duration) -> u64 {
    signed_ms.saturating_sub(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

// ---- verdict proof ---------------------------------------------------------------------

/// What a sender may conclude from the verdict of one content frame. This is the
/// whole of ADR §5 for the transport leg:
///
/// * accepted **with** the receiver's `queued`/`held` receipt: that receipt;
/// * refused as declined **with** the receiver's typed `refused(reason)`: refused;
/// * refused as not admitted (fresh admission denied before ingest) or expired
///   (closed before any ingest): refused;
/// * everything else is `unknown(last_confirmed)`: `Unavailable` (which can settle
///   later), a replay/feed refusal (cannot prove the original was not delivered),
///   a class with no typed proof, an accepted frame without a mailbox receipt, and
///   no answer at all. None of those is ever `not sent` or `refused`.
#[must_use]
pub fn proof_from_verdict(
    outcome: FrameOutcome,
    answer: Option<&str>,
    last: LastConfirmed,
) -> DeliveryReceipt {
    let typed = answer
        .and_then(Answer::decode)
        .and_then(|answer| match answer {
            Answer::Verdict { v, receipt } if v == WIRE_VERSION => Some(receipt),
            _ => None,
        });
    match (outcome, typed) {
        (
            FrameOutcome::Accepted,
            Some(r @ (DeliveryReceipt::Queued | DeliveryReceipt::Held(_))),
        ) => r,
        (FrameOutcome::Refused(FrameRefusal::Declined), Some(DeliveryReceipt::Refused(reason))) => {
            DeliveryReceipt::Refused(reason)
        }
        // Not admitted proves no effect, and nothing about why: never "revoked".
        (FrameOutcome::Refused(FrameRefusal::NotAdmitted), _) => {
            DeliveryReceipt::Refused(RefusalReason::NotAdmitted)
        }
        (FrameOutcome::Refused(FrameRefusal::Expired), _) => {
            DeliveryReceipt::Refused(RefusalReason::Expired)
        }
        _ => DeliveryReceipt::Unknown(last),
    }
}

/// Whether a negative verdict is the receiver's typed `pending`: refused as
/// unavailable **and** carrying [`Answer::Pending`] for this wire version. Only a
/// description of why the receipt is `unknown`; it never changes that receipt
/// ([`proof_from_verdict`] ignores it) and no other outcome can be pending.
#[must_use]
pub fn decision_pending_from_verdict(outcome: FrameOutcome, answer: Option<&str>) -> bool {
    matches!(outcome, FrameOutcome::Refused(FrameRefusal::Unavailable))
        && matches!(
            answer.and_then(Answer::decode),
            Some(Answer::Pending { v }) if v == WIRE_VERSION
        )
}

// ---- sender ----------------------------------------------------------------------------

/// One observable step of one attempt. Body-free.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub receipt: DeliveryReceipt,
    /// Authenticated evidence that arrived after the attempt turned `unknown`; it
    /// never rewrites the unknown.
    pub late: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub events: Vec<Observed>,
    /// Pass this as `after` to receive only newer events.
    pub next: usize,
    /// True once no later non-late receipt can follow (refused, not sent,
    /// answered, or unknown).
    pub terminal: bool,
    /// The receiver said this attempt is parked on its writer's open consent card
    /// (a typed `pending`, carried beside the negative `unavailable`). The receipt
    /// stays `unknown(last_confirmed)`; this is why. It clears when authenticated
    /// evidence arrives, and is never persisted (a restart forgets it).
    #[serde(default)]
    pub decision_pending: bool,
}

/// What `submit_request` needs from a caller that holds the operator's authority.
#[derive(Clone, Debug)]
pub struct SendRequest {
    pub peer: PeerId,
    pub author: LocalAuthor,
    pub thread: Option<ThreadId>,
    pub intent: DeliveryIntent,
    pub mode: DeliveryMode,
    pub body: String,
}

/// The ids of a submitted attempt, for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submitted {
    pub attempt: AttemptId,
    pub thread: ThreadId,
    pub message: MessageId,
}

/// A message this host's own agent handed over (the `converse_with_peer` tool), kept briefly
/// so the writer's front can show it on the Stage as it shows the writer's own sends. The
/// text is this host's own agent's, read back only by the trusted-local writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSend {
    /// Position in this process's order of agent sends (starts at 1).
    pub seq: u64,
    pub alias: String,
    pub attempt: AttemptId,
    pub thread: ThreadId,
    pub message: MessageId,
    pub mode: DeliveryMode,
    /// The ask a reply answers.
    pub in_reply_to: Option<MessageId>,
    pub body: String,
    pub at: std::time::Instant,
}

/// Agent sends one process keeps for its writer's front to read.
const MAX_AGENT_SENDS: usize = 8;

#[derive(Default)]
struct AgentSends {
    next: u64,
    kept: VecDeque<AgentSend>,
}

struct Lane {
    position: FeedPosition,
}

struct Tracked {
    peer: PeerId,
    /// `None` for an attempt recovered from the store: history only. Its session is
    /// gone, so no fresh evidence can ever match it.
    source: Option<SessionIncarnation>,
    destination: SessionIncarnation,
    thread: ThreadId,
    message: MessageId,
    /// The ask this attempt answers, so the host retires exactly that marker once the
    /// asker accepts the reply.
    replies_to: Option<AskHandle>,
    /// The receiver's grant this attempt was sent under; a receipt must echo it.
    grant: Option<GrantId>,
    events: Vec<Observed>,
    terminal: bool,
    /// See [`Observation::decision_pending`].
    decision_pending: bool,
}

#[derive(Default)]
struct Attempts {
    by_id: HashMap<AttemptId, Tracked>,
    order: VecDeque<AttemptId>,
}

/// The sending half: negotiation, durable intent, one signed write, and the
/// mapping of everything the receiver says back onto the seven receipts.
pub struct ConversationLink {
    me: std::sync::Weak<Self>,
    transport: Arc<dyn PeerTransport>,
    signer: AgentSigner,
    host: Arc<dyn ConversationHost>,
    store: Arc<dyn AttemptStore>,
    wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    lanes: parking_lot::Mutex<HashMap<PeerId, Arc<Mutex<Lane>>>>,
    attempts: parking_lot::Mutex<Attempts>,
    agent_sends: parking_lot::Mutex<AgentSends>,
    changed: Notify,
    counter: AtomicU64,
    max_tracked: usize,
}

fn random_id(prefix: &str) -> String {
    let mut bytes = [0_u8; 8];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}

impl ConversationLink {
    pub fn new(
        transport: Arc<dyn PeerTransport>,
        signer: AgentSigner,
        host: Arc<dyn ConversationHost>,
        store: Arc<dyn AttemptStore>,
        wall_ms: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::with_tracking_limit(transport, signer, host, store, wall_ms, MAX_TRACKED)
    }

    /// [`Self::new`] with an explicit bound on the attempts this process keeps
    /// observable. Attempts the store recovered after a crash are projected into
    /// that tracking as history (never as something fresh evidence can match).
    pub fn with_tracking_limit(
        transport: Arc<dyn PeerTransport>,
        signer: AgentSigner,
        host: Arc<dyn ConversationHost>,
        store: Arc<dyn AttemptStore>,
        wall_ms: impl Fn() -> i64 + Send + Sync + 'static,
        max_tracked: usize,
    ) -> Arc<Self> {
        let link = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            transport,
            signer,
            host,
            store,
            wall_ms: Arc::new(wall_ms),
            lanes: parking_lot::Mutex::new(HashMap::new()),
            attempts: parking_lot::Mutex::new(Attempts::default()),
            agent_sends: parking_lot::Mutex::new(AgentSends::default()),
            changed: Notify::new(),
            counter: AtomicU64::new(0),
            max_tracked: max_tracked.max(1),
        });
        link.recover_tracking();
        link
    }

    /// Project what the durable store recovered into this process's observable
    /// tracking: the newest attempts that fit, as read-only history. A recovered
    /// attempt has no session of ours any more, so it never matches new evidence.
    fn recover_tracking(&self) {
        let mut records = self.store.records();
        let skip = records.len().saturating_sub(self.max_tracked);
        let mut attempts = self.attempts.lock();
        for record in records.drain(skip..) {
            let Principal::Paired { peer, .. } = &record.destination.principal else {
                continue;
            };
            let mut events = Vec::new();
            if let Some(receipt) = record.receipt.clone() {
                events.push(Observed {
                    receipt,
                    late: false,
                });
            }
            if let Some(receipt) = record.late.clone() {
                events.push(Observed {
                    receipt,
                    late: true,
                });
            }
            let terminal = record.receipt.as_ref().is_some_and(|r| r.is_terminal());
            attempts.order.push_back(record.id.clone());
            attempts.by_id.insert(
                record.id.clone(),
                Tracked {
                    peer: peer.clone(),
                    source: None,
                    destination: record.destination.incarnation,
                    thread: record.thread.clone(),
                    message: record.message.clone(),
                    replies_to: None,
                    grant: record.destination.grant.clone(),
                    events,
                    terminal,
                    decision_pending: false,
                },
            );
        }
    }

    /// End the observation of every attempt whose horizon has passed without a final
    /// receipt: it becomes `unknown(last_confirmed)` (never resent), which frees its
    /// tracking slot, and no later evidence is taken for it.
    fn sweep(&self, now_unix: u64) {
        for record in self.store.records() {
            let open = record.receipt.as_ref().is_none_or(|r| !r.is_terminal());
            if open && now_unix >= record.observe_until_unix_ms {
                // The observation ended: nothing is parked any more, only unknown.
                if let Some(tracked) = self.attempts.lock().by_id.get_mut(&record.id) {
                    tracked.decision_pending = false;
                }
                self.finish(&record.id, DeliveryReceipt::Unknown(LastConfirmed::Nothing));
            }
        }
    }

    #[must_use]
    pub fn local_peer(&self) -> PeerId {
        self.signer.identity().peer_id.clone()
    }

    fn lane(&self, peer: &PeerId) -> Arc<Mutex<Lane>> {
        Arc::clone(self.lanes.lock().entry(peer.clone()).or_insert_with(|| {
            Arc::new(Mutex::new(Lane {
                position: FeedPosition::start(),
            }))
        }))
    }

    /// Sign and send one frame on `peer`'s lane. The lane's position is only
    /// advanced by an accepted frame; an unanswered one leaves it to be learned
    /// again from the next hello (the receiver is the authority for it).
    async fn send_frame(
        &self,
        lane: &mut Lane,
        peer: &PeerId,
        frame: &Frame,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let local = self.local_peer();
        let body = serde_json::to_value(frame)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let sender = AgentId::from_peer_path(&format!("{}/{SENDER_SUFFIX}", local.as_str()))
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let recipient = AgentId::from_peer_path(&format!("{}/{RECIPIENT_SUFFIX}", local.as_str()))
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let now = (self.wall_ms)();
        let id = format!(
            "conv-{}-{now}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        );
        let envelope = self
            .signer
            .sign(
                sender,
                recipient,
                CorrelationId::new(&id),
                MessageKind::Conversation,
                String::new(),
                lane.position.next_sequence,
                now.saturating_add(FRAME_TTL_MS),
                id,
                lane.position.prev_hash.clone(),
                body,
            )
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let sequence = envelope.header.sequence;
        let hash = entry_hash(&envelope.header)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let verdict = self.transport.send_to(peer, envelope).await?;
        if verdict.outcome().is_accepted() {
            lane.position = FeedPosition::advanced(sequence, hash);
        }
        Ok(verdict)
    }

    /// The content-free exchange that obtains the receiver's current incarnation
    /// (ADR §2). Any failure, including a legacy peer that cannot decode the frame
    /// or a host with conversation off, is a refusal *before* any content exists.
    pub async fn negotiate(&self, peer: &PeerId) -> Result<DestinationBinding, NotSentReason> {
        let paired = self
            .host
            .paired(peer)
            .await
            .ok_or(NotSentReason::Preflight)?;
        if !self.host.sends_to(peer) {
            return Err(NotSentReason::NotAuthorized);
        }
        let lane = self.lane(peer);
        let mut lane = lane.lock().await;
        let hello = Frame::Hello(HelloBody {
            v: WIRE_VERSION,
            to: peer.as_str().to_owned(),
        });
        let mut verdict = self
            .send_frame(&mut lane, peer, &hello)
            .await
            .map_err(|_| NotSentReason::Preflight)?;
        if let Some(next) = verdict.guided_retry(&lane.position) {
            lane.position = next;
            verdict = self
                .send_frame(&mut lane, peer, &hello)
                .await
                .map_err(|_| NotSentReason::Preflight)?;
        }
        let offered = verdict
            .outcome()
            .is_accepted()
            .then(|| verdict.answer().and_then(Answer::decode))
            .flatten();
        match offered {
            Some(Answer::Offer {
                v,
                to,
                incarnation,
                grant,
            }) if v == WIRE_VERSION && to == self.local_peer().as_str() => Ok(DestinationBinding {
                principal: Principal::Paired {
                    peer: peer.clone(),
                    pair_generation: paired.generation,
                },
                incarnation,
                grant: Some(grant),
            }),
            _ => Err(NotSentReason::Preflight),
        }
    }

    /// Negotiate, build the item from the operator's request and submit it.
    pub async fn submit_request(&self, request: SendRequest) -> Result<Submitted, SubmitError> {
        // A model's send needs the operator's separate, target-scoped permission,
        // checked before anything is written (not even the hello).
        if !matches!(request.author, LocalAuthor::Writer)
            && !self.host.agent_may_send(&request.peer)
        {
            return Err(SubmitError::NotSent(NotSentReason::NotAuthorized));
        }
        let peer = request.peer.clone();
        let agent_note = (!matches!(request.author, LocalAuthor::Writer)).then(|| {
            (
                request.mode,
                match &request.intent {
                    DeliveryIntent::Reply(parent) => Some(parent.message.clone()),
                    _ => None,
                },
                request.body.clone(),
            )
        });
        let destination = self
            .negotiate(&request.peer)
            .await
            .map_err(SubmitError::NotSent)?;
        let preflight = SubmitError::NotSent(NotSentReason::Preflight);
        let thread = match (&request.intent, request.thread) {
            (DeliveryIntent::Reply(parent), _) => parent.thread.clone(),
            (_, Some(thread)) => thread,
            (_, None) => ThreadId::parse(random_id("t-")).map_err(|_| preflight.clone())?,
        };
        let message = MessageId::parse(random_id("m-")).map_err(|_| preflight.clone())?;
        let item = ConversationItem::new(ItemParts {
            intent: request.intent,
            thread: thread.clone(),
            message: message.clone(),
            mode: request.mode,
            origin: Origin::local(request.author, self.host.local()),
            source_incarnation: self.host.incarnation(),
            destination: destination.clone(),
            body: request.body,
        })
        .map_err(|_| preflight)?;
        let handle = SendHandle::authorize(destination);
        let attempt = self.submit_item(&handle, item).await?;
        if let Some(note) = agent_note {
            self.note_agent_send(&peer, attempt.clone(), &thread, &message, note)
                .await;
        }
        Ok(Submitted {
            attempt,
            thread,
            message,
        })
    }

    /// Keep one agent send for the writer's front. A peer that is no longer a confirmed
    /// pairing has no alias to show it under, and nothing is kept.
    async fn note_agent_send(
        &self,
        peer: &PeerId,
        attempt: AttemptId,
        thread: &ThreadId,
        message: &MessageId,
        (mode, in_reply_to, body): (DeliveryMode, Option<MessageId>, String),
    ) {
        let Some(paired) = self.host.paired(peer).await else {
            return;
        };
        let mut sends = self.agent_sends.lock();
        sends.next += 1;
        let seq = sends.next;
        if sends.kept.len() == MAX_AGENT_SENDS {
            sends.kept.pop_front();
        }
        sends.kept.push_back(AgentSend {
            seq,
            alias: paired.alias,
            attempt,
            thread: thread.clone(),
            message: message.clone(),
            mode,
            in_reply_to,
            body,
            at: std::time::Instant::now(),
        });
    }

    /// The agent sends after `after` (0 reads all that are kept), oldest first, and the
    /// position to ask from next time.
    #[must_use]
    pub fn agent_sends_after(&self, after: u64) -> (Vec<AgentSend>, u64) {
        let sends = self.agent_sends.lock();
        let items = sends
            .kept
            .iter()
            .filter(|send| send.seq > after)
            .cloned()
            .collect();
        (items, sends.next.max(after))
    }

    async fn submit_item(
        &self,
        handle: &SendHandle,
        item: ConversationItem,
    ) -> Result<AttemptId, SubmitError> {
        let not_sent = |reason| SubmitError::NotSent(reason);
        let Principal::Paired { peer, .. } = item.destination().principal.clone() else {
            return Err(not_sent(NotSentReason::Preflight));
        };
        let agent_authored = matches!(
            item.origin(),
            Origin::Local { author, .. } if !matches!(author, LocalAuthor::Writer)
        );
        if !handle.authorizes(&item)
            || !self.host.sends_to(&peer)
            || (agent_authored && !self.host.agent_may_send(&peer))
        {
            return Err(not_sent(NotSentReason::NotAuthorized));
        }
        if item.source_incarnation() != self.host.incarnation() {
            return Err(not_sent(NotSentReason::Preflight));
        }
        // The authority this send was negotiated under must still be the one in force:
        // a pairing that was revoked, replaced or made unknown since the handle was
        // minted sends nothing (this is a fresh decision, not the handle's memory).
        let Principal::Paired {
            pair_generation, ..
        } = &item.destination().principal
        else {
            return Err(not_sent(NotSentReason::Preflight));
        };
        let pair_generation = *pair_generation;
        if !self.send_authority_holds(&peer, pair_generation).await {
            return Err(not_sent(NotSentReason::NotAuthorized));
        }
        let content = self.content_of(&peer, &item).map_err(not_sent)?;
        let now_unix = u64::try_from((self.wall_ms)()).unwrap_or(0);
        self.sweep(now_unix);
        let attempt =
            AttemptId::parse(random_id("a-")).map_err(|_| not_sent(NotSentReason::Preflight))?;
        let record = AttemptRecord::begin(
            attempt.clone(),
            &item,
            now_unix,
            now_unix.saturating_add(OBSERVE_HORIZON_MS),
        );
        {
            let mut attempts = self.attempts.lock();
            while attempts.by_id.len() >= self.max_tracked {
                // Tracking follows the durable horizon: an attempt is dropped once it
                // is resolved or its observation window has closed, never while it is
                // a live uncertainty (a queued send or an `unknown` that may still
                // hear late evidence).
                let Some(victim) = attempts.order.iter().position(|id| {
                    self.store
                        .get(id)
                        .is_none_or(|record| !record.is_live_uncertainty(now_unix))
                }) else {
                    return Err(not_sent(NotSentReason::StoreFull));
                };
                if let Some(id) = attempts.order.remove(victim) {
                    attempts.by_id.remove(&id);
                }
            }
        }
        // The durable, body-free intent goes down before the first possible write.
        self.store
            .begin(&record, now_unix)
            .map_err(|error| not_sent(error.not_sent()))?;
        if let Some(ask) = item.ask_handle() {
            if self.host.register_ask(ask, OBSERVE_HORIZON_MS).is_err() {
                self.finish(&attempt, DeliveryReceipt::NotSent(NotSentReason::Preflight));
                return Err(not_sent(NotSentReason::Preflight));
            }
        }
        {
            let mut attempts = self.attempts.lock();
            attempts.order.push_back(attempt.clone());
            attempts.by_id.insert(
                attempt.clone(),
                Tracked {
                    peer: peer.clone(),
                    source: Some(item.source_incarnation()),
                    destination: item.destination().incarnation,
                    thread: item.thread().clone(),
                    message: item.message().clone(),
                    replies_to: match item.intent() {
                        DeliveryIntent::Reply(parent) => Some(parent.clone()),
                        _ => None,
                    },
                    grant: item.destination().grant.clone(),
                    events: Vec::new(),
                    terminal: false,
                    decision_pending: false,
                },
            );
        }
        let link = self
            .me
            .upgrade()
            .ok_or(not_sent(NotSentReason::Preflight))?;
        let id = attempt.clone();
        tokio::spawn(async move {
            link.dispatch(id, peer, pair_generation, content).await;
        });
        Ok(attempt)
    }

    /// Whether the pairing the send was negotiated under (this endpoint's own grant
    /// generation) is still the confirmed one. Anything else, unknown included, is no.
    async fn send_authority_holds(&self, peer: &PeerId, pair_generation: u64) -> bool {
        self.host
            .paired(peer)
            .await
            .is_some_and(|paired| paired.generation == pair_generation)
            && self.host.sends_to(peer)
    }

    fn content_of(
        &self,
        peer: &PeerId,
        item: &ConversationItem,
    ) -> Result<ContentBody, NotSentReason> {
        let intent = match item.intent() {
            DeliveryIntent::Ask(addressee) => WireIntent::Ask {
                addressee: *addressee,
            },
            DeliveryIntent::Text => WireIntent::Text,
            DeliveryIntent::Reply(parent) => {
                // A reply goes to the peer that asked, from the session that was
                // asked; anything else is not an answer to that ask.
                let asker_is_peer = matches!(&parent.asker,
                    Principal::Paired { peer: asker, .. } if asker == peer);
                if !asker_is_peer
                    || parent.addressee != Principal::Local(self.host.local())
                    || parent.addressee_incarnation != self.host.incarnation()
                {
                    return Err(NotSentReason::Preflight);
                }
                WireIntent::Reply {
                    parent: WireParent {
                        thread: parent.thread.clone(),
                        message: parent.message.clone(),
                        asker_incarnation: parent.asker_incarnation,
                        addressee_incarnation: parent.addressee_incarnation,
                    },
                }
            }
        };
        // A paired destination without the receiver's grant was never negotiated.
        let grant = item
            .destination()
            .grant
            .clone()
            .ok_or(NotSentReason::Preflight)?;
        Ok(ContentBody {
            v: WIRE_VERSION,
            to: peer.as_str().to_owned(),
            thread: item.thread().clone(),
            message: item.message().clone(),
            intent,
            mode: item.mode(),
            from_incarnation: item.source_incarnation(),
            to_incarnation: item.destination().incarnation,
            grant,
            body: item.body().to_owned(),
        })
    }

    /// Record this side's own conclusion about an attempt (a verdict, a failure, the
    /// end of its observation): durable first, then observable.
    fn finish(&self, attempt: &AttemptId, receipt: DeliveryReceipt) {
        if let Ok(stored) = self.store.update(attempt, AttemptUpdate::Receipt(receipt)) {
            self.publish(attempt, stored.receipt, false);
        }
    }

    /// Authenticated evidence about an attempt. One ordered path: the store
    /// classifies it against the record's current state under its own
    /// serialization, and only an effective change (a first, stronger milestone) is
    /// published, as what was *stored*. A repeat, weaker evidence or anything after
    /// a final receipt is refused and changes, persists and notifies nothing.
    fn evidence(&self, attempt: &AttemptId, evidence: DeliveryReceipt) -> bool {
        // No event cap: the record admits only strictly stronger milestones (rank
        // rises; the one same-rank step is held -> queued) and one final outcome, so
        // an attempt's events are bounded by that order and a flood is all no-ops.
        let Ok(stored) = self
            .store
            .update(attempt, AttemptUpdate::Evidence(evidence))
        else {
            return false;
        };
        // Evidence is the decision: it is no longer parked.
        if let Some(tracked) = self.attempts.lock().by_id.get_mut(attempt) {
            tracked.decision_pending = false;
        }
        if matches!(stored.receipt, Some(DeliveryReceipt::Unknown(_))) {
            self.publish(attempt, stored.late, true);
        } else {
            self.publish(attempt, stored.receipt, false);
        }
        true
    }

    /// Make a stored change observable. A late event never clears the attempt's
    /// terminal state.
    fn publish(&self, attempt: &AttemptId, receipt: Option<DeliveryReceipt>, late: bool) {
        let Some(receipt) = receipt else { return };
        let mut replies_to = None;
        {
            let mut attempts = self.attempts.lock();
            if let Some(tracked) = attempts.by_id.get_mut(attempt) {
                if !late {
                    tracked.terminal =
                        receipt.is_terminal() || matches!(receipt, DeliveryReceipt::Unknown(_));
                }
                if matches!(
                    receipt,
                    DeliveryReceipt::Queued
                        | DeliveryReceipt::Admitted
                        | DeliveryReceipt::Answered(_)
                ) {
                    replies_to = tracked.replies_to.clone();
                }
                tracked.events.push(Observed { receipt, late });
            }
        }
        // The asker accepted our reply: only that ask's waiting marker is retired.
        if let Some(ask) = replies_to {
            self.host.reply_accepted(&ask);
        }
        self.changed.notify_waiters();
    }

    async fn dispatch(
        self: Arc<Self>,
        attempt: AttemptId,
        peer: PeerId,
        pair_generation: u64,
        content: ContentBody,
    ) {
        let lane = self.lane(&peer);
        let mut lane = lane.lock().await;
        // Waiting for the lane is an await: the pairing may have changed while this
        // send queued behind another frame. Decide again, immediately before the write;
        // nothing has left this host, so a refusal here is `not sent`.
        if !self.send_authority_holds(&peer, pair_generation).await {
            drop(lane);
            self.finish(
                &attempt,
                DeliveryReceipt::NotSent(NotSentReason::NotAuthorized),
            );
            return;
        }
        let result = self
            .send_frame(&mut lane, &peer, &Frame::Content(content))
            .await;
        drop(lane);
        let receipt = match result {
            Ok(verdict) => {
                if decision_pending_from_verdict(verdict.outcome(), verdict.answer()) {
                    if let Some(tracked) = self.attempts.lock().by_id.get_mut(&attempt) {
                        tracked.decision_pending = true;
                    }
                }
                proof_from_verdict(verdict.outcome(), verdict.answer(), LastConfirmed::Nothing)
            }
            // Failures that provably precede any write (no route, no dial, a
            // refused identity) are `not sent`; a stream failure may have carried
            // bytes and is not.
            Err(PeerTransportError::Send(_)) => DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            Err(_) => DeliveryReceipt::NotSent(NotSentReason::Preflight),
        };
        self.finish(&attempt, receipt);
    }

    /// Follow one attempt: events after `after`, waiting up to `wait` for news.
    /// Returns as soon as there is any, so late evidence for an attempt that is
    /// already `unknown` is observable the same way as the first receipt.
    pub async fn observe(
        &self,
        attempt: &AttemptId,
        after: usize,
        wait: Duration,
    ) -> Option<Observation> {
        let deadline = tokio::time::Instant::now() + wait;
        self.sweep(u64::try_from((self.wall_ms)()).unwrap_or(0));
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let attempts = self.attempts.lock();
                let tracked = attempts.by_id.get(attempt)?;
                if tracked.events.len() > after {
                    return Some(Observation {
                        events: tracked.events[after.min(tracked.events.len())..].to_vec(),
                        next: tracked.events.len(),
                        terminal: tracked.terminal,
                        decision_pending: tracked.decision_pending,
                    });
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.sweep(u64::try_from((self.wall_ms)()).unwrap_or(0));
                let attempts = self.attempts.lock();
                let tracked = attempts.by_id.get(attempt)?;
                return Some(Observation {
                    events: tracked.events[after.min(tracked.events.len())..].to_vec(),
                    next: tracked.events.len(),
                    terminal: tracked.terminal,
                    decision_pending: tracked.decision_pending,
                });
            }
        }
    }

    /// The 26.2 revoke event for `peer` reached this session: nothing pending from
    /// or for it survives, and a late frame of the revoked generation is refused.
    pub async fn peer_revoked(&self, peer: &PeerId) {
        self.host.peer_revoked(peer).await;
    }

    /// Asks addressed to this side that still wait for a reply.
    #[must_use]
    pub fn open_asks(&self) -> Vec<(AskHandle, AskAddressee)> {
        self.host.reply_wanted()
    }

    fn attempt_for(
        &self,
        peer: &PeerId,
        thread: &ThreadId,
        message: &MessageId,
    ) -> Option<AttemptId> {
        let attempts = self.attempts.lock();
        attempts
            .order
            .iter()
            .rev()
            .find(|id| {
                attempts.by_id.get(*id).is_some_and(|t| {
                    &t.peer == peer && &t.thread == thread && &t.message == message
                })
            })
            .cloned()
    }

    /// Apply authenticated evidence from `peer` about one of our messages. It
    /// must name a message this session sent to that peer, under both
    /// incarnations; anything else changes nothing. A receipt before the attempt
    /// is `unknown` advances it; after, it is recorded as late and never rewrites
    /// the unknown.
    pub fn apply_receipt(&self, peer: &PeerId, body: &ReceiptBody) -> bool {
        if body.v != WIRE_VERSION || body.to != self.local_peer().as_str() {
            return false;
        }
        let evidence = match &body.receipt {
            // What the receiver reports about its own mailbox. `admitted` here is the
            // receiver's claim, not evidence the sender could verify.
            DeliveryReceipt::Queued
            | DeliveryReceipt::Held(_)
            | DeliveryReceipt::Admitted
            | DeliveryReceipt::Refused(_) => body.receipt.clone(),
            // `answered` is this side's own conclusion, minted only from a reply its
            // own mailbox matched to the ask (`note_local`); a peer cannot assert it.
            // `not sent` and `unknown` are likewise conclusions only the sender draws.
            DeliveryReceipt::Answered(_)
            | DeliveryReceipt::NotSent(_)
            | DeliveryReceipt::Unknown(_) => return false,
        };
        let Some(attempt) = self.attempt_for(peer, &body.thread, &body.message) else {
            return false;
        };
        {
            let attempts = self.attempts.lock();
            let Some(tracked) = attempts.by_id.get(&attempt) else {
                return false;
            };
            if tracked.source != Some(body.to_incarnation)
                || tracked.destination != body.from_incarnation
                || tracked.grant.as_ref() != Some(&body.grant)
            {
                return false;
            }
        }
        let now_unix = u64::try_from((self.wall_ms)()).unwrap_or(0);
        // Evidence after the observation horizon is refused; the horizon itself ends
        // the observation as `unknown(last_confirmed)`.
        let expired = self
            .store
            .get(&attempt)
            .is_none_or(|record| now_unix >= record.observe_until_unix_ms);
        if expired {
            self.sweep(now_unix);
            return false;
        }
        self.evidence(&attempt, evidence);
        true
    }

    /// Record something this host itself established about a message it sent (a
    /// matched answer accepted by its own mailbox).
    pub fn note_local(
        &self,
        peer: &PeerId,
        thread: &ThreadId,
        message: &MessageId,
        receipt: DeliveryReceipt,
    ) {
        let Some(attempt) = self.attempt_for(peer, thread, message) else {
            return;
        };
        // A recovered attempt is history only: its session is gone.
        let live = self
            .attempts
            .lock()
            .by_id
            .get(&attempt)
            .is_some_and(|tracked| tracked.source.is_some());
        if live {
            self.evidence(&attempt, receipt);
        }
    }

    /// Send one receipt about a message `peer` sent us (body-free; it receives no
    /// receipt of its own). Best effort: a receiver that cannot be reached simply
    /// leaves the sender at its last milestone.
    pub async fn send_receipt(&self, peer: &PeerId, body: ReceiptBody) -> bool {
        let lane = self.lane(peer);
        let mut lane = lane.lock().await;
        let frame = Frame::Receipt(body);
        let Ok(mut verdict) = self.send_frame(&mut lane, peer, &frame).await else {
            return false;
        };
        if let Some(next) = verdict.guided_retry(&lane.position) {
            lane.position = next;
            let Ok(again) = self.send_frame(&mut lane, peer, &frame).await else {
                return false;
            };
            verdict = again;
        }
        verdict.outcome().is_accepted()
    }
}

#[async_trait]
impl ConversationDelivery for ConversationLink {
    async fn submit(
        &self,
        handle: &SendHandle,
        item: ConversationItem,
    ) -> Result<AttemptId, SubmitError> {
        self.submit_item(handle, item).await
    }

    async fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult {
        self.host.watch(handle, cursor)
    }
}

// ---- receiver --------------------------------------------------------------------------

/// How the transport ingress must settle its replay reservation for a frame.
pub enum Settle {
    /// The frame was taken: advance the sender's feed.
    Commit,
    /// Nothing about it was taken: the position may be reused.
    Rollback,
    /// The decision is still pending (a consent card is open) and the sender was
    /// told `unavailable`. The frame is consumed all the same: its feed position is
    /// committed now, so a parked decision never suspends the peer's other frames
    /// (a legacy signed ping included), and the late outcome reaches the sender as
    /// separately attributed late evidence.
    Pending,
}

pub struct Handled {
    pub reply: FrameReply,
    pub settle: Settle,
}

impl Handled {
    fn refuse(class: FrameRefusal) -> Self {
        Self {
            reply: FrameReply::refused(class),
            settle: Settle::Rollback,
        }
    }
}

/// The receiving dispatcher for `MessageKind::Conversation` frames. It sees only
/// frames the ingress has already verified (pin, signature, validity, replay).
pub struct ConversationWire {
    host: Arc<dyn ConversationHost>,
    link: Arc<ConversationLink>,
    deadline: Duration,
    /// Content frames being decided per peer (bounded, so parked decisions cannot
    /// pile up while their replay position is already committed).
    in_flight: Arc<parking_lot::Mutex<HashMap<PeerId, usize>>>,
}

/// One content frame being decided; releases its peer's slot when the decision (or
/// its late receipt) is over.
struct InFlight {
    counts: Arc<parking_lot::Mutex<HashMap<PeerId, usize>>>,
    peer: PeerId,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut counts = self.counts.lock();
        if let Some(count) = counts.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.peer);
            }
        }
    }
}

impl ConversationWire {
    /// Longest the receiver waits to decide before it answers `Unavailable` and
    /// lets the decision settle later. Shorter than the transport's own verdict
    /// timeout, so the sender hears something.
    pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(15);

    pub fn new(host: Arc<dyn ConversationHost>, link: Arc<ConversationLink>) -> Self {
        Self {
            host,
            link,
            deadline: Self::DEFAULT_DEADLINE,
            in_flight: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    fn begin_content(&self, peer: &PeerId) -> Option<InFlight> {
        let mut counts = self.in_flight.lock();
        let count = counts.entry(peer.clone()).or_insert(0);
        if *count >= MAX_CONTENT_IN_FLIGHT_PER_PEER {
            return None;
        }
        *count += 1;
        Some(InFlight {
            counts: Arc::clone(&self.in_flight),
            peer: peer.clone(),
        })
    }

    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub async fn handle(
        &self,
        peer: PeerId,
        envelope: AgentEnvelope<Value>,
        now_ms: i64,
    ) -> Handled {
        // The signed validity runs from here: nothing later (the pairing lookup, the
        // spawn) restarts it.
        let arrived = std::time::Instant::now();
        let Ok(frame) = serde_json::from_value::<Frame>(envelope.body.clone()) else {
            return Handled::refuse(FrameRefusal::Malformed);
        };
        let local = self.link.local_peer();
        let Some(paired) = self.host.paired(&peer).await else {
            return Handled::refuse(FrameRefusal::Declined);
        };
        match frame {
            Frame::Hello(hello) => {
                if hello.v != WIRE_VERSION || hello.to != local.as_str() {
                    return Handled::refuse(FrameRefusal::Malformed);
                }
                if !self.host.receives_from(&peer) {
                    return Handled::refuse(FrameRefusal::Declined);
                }
                let answer = Answer::Offer {
                    v: WIRE_VERSION,
                    to: peer.as_str().to_owned(),
                    incarnation: self.host.incarnation(),
                    grant: paired.grant.clone(),
                };
                Handled {
                    reply: FrameReply::accepted().with_answer(answer.encode()),
                    settle: Settle::Commit,
                }
            }
            Frame::Receipt(receipt) => {
                // Evidence only: a message of ours, from this peer, under both
                // incarnations. Never a cause of anything else.
                if self.link.apply_receipt(&peer, &receipt) {
                    Handled {
                        reply: FrameReply::accepted(),
                        settle: Settle::Commit,
                    }
                } else {
                    Handled::refuse(FrameRefusal::Malformed)
                }
            }
            Frame::Content(content) => {
                self.content(
                    peer,
                    paired,
                    content,
                    envelope.header.not_after,
                    now_ms,
                    arrived,
                )
                .await
            }
        }
    }

    async fn content(
        &self,
        peer: PeerId,
        paired: PairedPeer,
        content: ContentBody,
        not_after: i64,
        now_ms: i64,
        arrived: std::time::Instant,
    ) -> Handled {
        if content.v != WIRE_VERSION
            || content.to != self.link.local_peer().as_str()
            || !self.host.receives_from(&peer)
        {
            return Handled::refuse(FrameRefusal::Malformed);
        }
        // The sender signed for the grant this receiver offered. If that is no longer
        // the receiver's qualified grant (revoked, or replaced by a re-pairing), the
        // content binds to authority that is gone: a definite decline with no effect.
        if content.grant != paired.grant {
            return Handled {
                reply: FrameReply::refused(FrameRefusal::Declined).with_answer(
                    Answer::Verdict {
                        v: WIRE_VERSION,
                        receipt: DeliveryReceipt::Refused(RefusalReason::Revoked),
                    }
                    .encode(),
                ),
                settle: Settle::Rollback,
            };
        }
        let intent = match content.intent {
            WireIntent::Text => DeliveryIntent::Text,
            WireIntent::Ask { addressee } => DeliveryIntent::Ask(addressee),
            // The parent is rebuilt in this receiver's own view: it is the asker
            // here, and the replier is the paired peer. A handle that does not
            // match an open ask of this session finds nothing in the mailbox.
            WireIntent::Reply { parent } => DeliveryIntent::Reply(AskHandle {
                asker: Principal::Local(self.host.local()),
                asker_incarnation: parent.asker_incarnation,
                addressee: Principal::Paired {
                    peer: peer.clone(),
                    pair_generation: paired.generation,
                },
                addressee_incarnation: parent.addressee_incarnation,
                thread: parent.thread,
                message: parent.message,
            }),
        };
        // The signed validity is taken as signed or not at all: one longer than this
        // receiver will honour is refused, not accepted with a shorter horizon.
        let signed_for_ms = not_after.saturating_sub(now_ms);
        if signed_for_ms > MAX_SIGNED_VALIDITY_MS {
            return Handled::refuse(FrameRefusal::Malformed);
        }
        let valid_for = u64::try_from(signed_for_ms).unwrap_or(0);
        let grant = paired.grant.clone();
        // Bound decisions in flight per peer before any card or mailbox effect.
        let Some(in_flight) = self.begin_content(&peer) else {
            return Handled::refuse(FrameRefusal::Unavailable);
        };
        let arrival = ContentArrival {
            peer: peer.clone(),
            paired,
            intent,
            thread: content.thread.clone(),
            message: content.message.clone(),
            mode: content.mode,
            source_incarnation: content.from_incarnation,
            destination_incarnation: content.to_incarnation,
            grant: content.grant.clone(),
            body: content.body,
            valid_for_ms: valid_for,
            arrived,
        };
        let (tx, mut rx) = oneshot::channel();
        let host = Arc::clone(&self.host);
        let link = Arc::clone(&self.link);
        let issuer = host.incarnation();
        tokio::spawn(async move {
            let _slot = in_flight;
            // The signed validity and the arrival instant go to the receiver as they
            // are; it takes the elapsed time off at the moment it fixes the horizon.
            let verdict = host.arrival(arrival).await;
            if let ArrivalVerdict::Decided {
                answered: Some((thread, ask, reply)),
                ..
            } = &verdict
            {
                link.note_local(&peer, thread, ask, DeliveryReceipt::Answered(reply.clone()));
            }
            if let Err(verdict) = tx.send(verdict) {
                // The sender already heard `Unavailable`: tell it what happened,
                // as separately attributed late evidence.
                let receipt = match verdict {
                    ArrivalVerdict::Decided { receipt, .. } => Some(receipt),
                    ArrivalVerdict::Refused(reason) => Some(DeliveryReceipt::Refused(reason)),
                    ArrivalVerdict::Malformed | ArrivalVerdict::Unavailable => None,
                };
                if let Some(receipt) = receipt {
                    // Best effort and bounded: a sender that cannot be reached stays at
                    // what it last confirmed; the parked task never lingers on it.
                    let _ = tokio::time::timeout(
                        LATE_RECEIPT_BOUND,
                        link.send_receipt(
                            &peer,
                            ReceiptBody {
                                v: WIRE_VERSION,
                                to: peer.as_str().to_owned(),
                                thread: content.thread,
                                message: content.message,
                                from_incarnation: issuer,
                                to_incarnation: content.from_incarnation,
                                grant,
                                receipt,
                            },
                        ),
                    )
                    .await;
                }
            }
        });
        let decided = match tokio::time::timeout(self.deadline, &mut rx).await {
            Ok(Ok(verdict)) => Some(verdict),
            Ok(Err(_)) => Some(ArrivalVerdict::Unavailable),
            Err(_) => {
                // Close first, then look once more: a decision that landed in this
                // instant must not be lost between the timer and the close.
                rx.close();
                rx.try_recv().ok()
            }
        };
        match decided {
            Some(ArrivalVerdict::Decided { receipt, .. }) => Handled {
                reply: FrameReply::accepted().with_answer(
                    Answer::Verdict {
                        v: WIRE_VERSION,
                        receipt,
                    }
                    .encode(),
                ),
                settle: Settle::Commit,
            },
            Some(ArrivalVerdict::Refused(reason)) => Handled {
                reply: FrameReply::refused(FrameRefusal::Declined).with_answer(
                    Answer::Verdict {
                        v: WIRE_VERSION,
                        receipt: DeliveryReceipt::Refused(reason),
                    }
                    .encode(),
                ),
                settle: Settle::Rollback,
            },
            Some(ArrivalVerdict::Malformed) => Handled::refuse(FrameRefusal::Malformed),
            Some(ArrivalVerdict::Unavailable) => Handled::refuse(FrameRefusal::Unavailable),
            // Parked on an open consent card: negative `unavailable`, typed `pending`.
            None => Handled {
                reply: FrameReply::refused(FrameRefusal::Unavailable)
                    .with_answer(Answer::Pending { v: WIRE_VERSION }.encode()),
                settle: Settle::Pending,
            },
        }
    }
}

#[cfg(test)]
mod validity_tests {
    use super::*;

    #[test]
    fn time_spent_after_arrival_comes_off_the_signed_validity() {
        assert_eq!(
            remaining_validity_ms(60_000, Duration::from_millis(250)),
            59_750
        );
        assert_eq!(remaining_validity_ms(1_000, Duration::from_secs(5)), 0);
    }
}

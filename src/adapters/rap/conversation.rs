//! The paired conversation on the wire (Story 26.3, slice 3; ADR-26-3-01 §§2, 5).
//!
//! Three signed frames of `MessageKind::Conversation` ride the existing RAP
//! envelope and the one authenticated iroh stream a frame already uses:
//!
//! * **hello**: content-free; the receiver answers with its session
//!   incarnation (§2). The sender obtains it fresh before every submission.
//! * **content**: one message. The signature covers the intended receiver, both
//!   incarnations, thread, message id, typed intent (and a reply's parent),
//!   delivery mode, item lifetime and text, so a replay into another session or a retargeted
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
use tokio::sync::{Mutex, oneshot};

use super::feed_lanes::FeedLanes;
use super::wire::{AgentSigner, entry_hash};
use crate::adapters::conversation::attempts::{AttemptTracker, ReceiptClaim};
pub use crate::adapters::conversation::attempts::{Observation, Observed};
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, AttemptId, AttemptIntent, ConversationItem, Cursor, DeliveryIntent,
    DeliveryMode, DeliveryReceipt, DestinationBinding, GrantId, ItemParts, LastConfirmed,
    LocalAuthor, LocalPrincipal, MessageId, NotSentReason, Origin, Principal, PrincipalKey,
    ReadHandle, RefusalReason, SendHandle, SessionIncarnation, ThreadId, WatchResult,
};
use crate::domain::models::{
    AgentEnvelope, AgentId, CorrelationId, FeedPosition, FrameOutcome, FrameRefusal, FrameReply,
    FrameVerdict, MAX_FRAME_ANSWER_BYTES, MessageKind, PeerId,
};
use crate::domain::ports::conversation_delivery::{
    AttemptStore, ConversationDelivery, SubmitError,
};
use crate::domain::ports::{PeerTransport, PeerTransportError};

/// The one wire version. An unknown version is refused, never guessed at.
pub const WIRE_VERSION: u32 = 1;
/// Signed validity of one conversation frame, in wall milliseconds: how long the *frame*
/// may take to reach its receiver. It bounds acceptance and replay, never how long the
/// message it carries may wait afterwards (that is the item lifetime, below).
pub const FRAME_TTL_MS: i64 = 60_000;
/// The longest a paired message lives at its receiver, from the instant its frame
/// arrives (D-186): held for consent or release, queued or not yet delivered. This is the
/// receiver's cap on the signed `lifetime_ms` and what a sender asks for by default.
pub const ITEM_LIFETIME_MS: u64 = 3_600_000;
/// The life of an interrupt, which stays the frame limit: an interrupt is bound to the
/// step that ran when it was sent, and a held one is stale long before an hour is out.
pub const INTERRUPT_LIFETIME_MS: u64 = 60_000;
/// What the receiver allows `mode` to live: a signed lifetime above it is cut to it.
#[must_use]
pub fn item_lifetime_cap_ms(mode: DeliveryMode) -> u64 {
    match mode {
        DeliveryMode::Interrupt => INTERRUPT_LIFETIME_MS,
        _ => ITEM_LIFETIME_MS,
    }
}
/// How long late authenticated evidence for one attempt is still attributed to it: the item
/// lifetime, plus the time the sender needs to reach the receiver (a hello and one frame,
/// each valid for [`FRAME_TTL_MS`]). The receiver's lifetime runs from the frame's arrival,
/// after the attempt began, so an observation of exactly the lifetime would end before
/// the receiver could tell the sender the item expired.
pub const OBSERVE_HORIZON_MS: u64 = ITEM_LIFETIME_MS + 2 * FRAME_TTL_MS as u64;
/// Attempts this process keeps observable; a live uncertainty is never evicted
/// before its observation horizon.
const MAX_TRACKED: usize = crate::adapters::conversation::attempts::MAX_TRACKED_ATTEMPTS;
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
    /// How long the sender wants the message to live at the receiver once its frame has
    /// arrived, in milliseconds. Signed with everything else, so it cannot be changed in
    /// transit; the receiver cuts it to [`item_lifetime_cap_ms`] and refuses zero.
    pub lifetime_ms: u64,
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
    /// How long the sender signed the *item* to live from `arrived`. Not the frame's
    /// validity, and not yet capped: the receiver cuts it to its own cap.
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

/// How many times a frame follows the receiver's feed-position guidance before it reports
/// the refusal it got.
const GUIDED_RETRIES: usize = 3;

/// How many of its model's newest sends a link remembers for the writer's display.
pub const MAX_AGENT_SENDS: usize = 8;

/// One message this session's model sent to a paired peer, body-free: who, which message,
/// what kind, how, and what the sender's own record says became of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSend {
    /// The sender-side attempt: one send, whatever its peer is called later.
    pub attempt: AttemptId,
    pub peer: PeerId,
    pub message: MessageId,
    pub kind: AttemptIntent,
    pub mode: DeliveryMode,
    /// The latest receipt of the record; `None` while no verdict is known.
    pub receipt: Option<DeliveryReceipt>,
    /// Evidence that arrived after the attempt turned `unknown`.
    pub late: Option<DeliveryReceipt>,
    pub created_unix_ms: u64,
}

/// The sending half: negotiation, durable intent, one signed write, and the
/// mapping of everything the receiver says back onto the seven receipts.
pub struct ConversationLink {
    me: std::sync::Weak<Self>,
    transport: Arc<dyn PeerTransport>,
    signer: AgentSigner,
    host: Arc<dyn ConversationHost>,
    wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    lanes: Arc<FeedLanes>,
    attempts: Arc<AttemptTracker>,
    counter: AtomicU64,
    /// The attempts this link's model began, newest last: memory only, bounded, ids only.
    /// What the writer reads of them comes from the sender record.
    agent_attempts: parking_lot::Mutex<VecDeque<AttemptId>>,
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
        let wall_ms: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(wall_ms);
        let accepted = Arc::clone(&host);
        let attempts = Arc::new(AttemptTracker::new(
            store,
            Arc::clone(&wall_ms),
            Arc::new(move |ask: &AskHandle| accepted.reply_accepted(ask)),
            max_tracked,
        ));
        Self::with_tracker(
            transport,
            signer,
            host,
            wall_ms,
            attempts,
            Arc::new(FeedLanes::default()),
        )
    }

    /// The link over a ready tracker. A daemon's paired and local links share one
    /// tracker, because one sender record has one owner and one horizon sweep. `lanes` are the
    /// feed positions every sender of frames to a peer shares (see [`FeedLanes`]).
    pub fn with_tracker(
        transport: Arc<dyn PeerTransport>,
        signer: AgentSigner,
        host: Arc<dyn ConversationHost>,
        wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        attempts: Arc<AttemptTracker>,
        lanes: Arc<FeedLanes>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            transport,
            signer,
            host,
            attempts,
            wall_ms,
            lanes,
            counter: AtomicU64::new(0),
            agent_attempts: parking_lot::Mutex::new(VecDeque::new()),
        })
    }

    /// The newest sends of this session's model to paired peers, newest first and at most
    /// `limit` (and [`MAX_AGENT_SENDS`]). The operator's own sends are not among them.
    #[must_use]
    pub fn recent_agent_sends(&self, limit: usize) -> Vec<AgentSend> {
        let ids: Vec<AttemptId> = self
            .agent_attempts
            .lock()
            .iter()
            .rev()
            .take(limit.min(MAX_AGENT_SENDS))
            .cloned()
            .collect();
        ids.iter()
            .filter_map(|id| {
                let record = self.attempts.record(id)?;
                let Principal::Paired { peer, .. } = record.destination.principal else {
                    return None;
                };
                Some(AgentSend {
                    attempt: record.id,
                    peer,
                    message: record.message,
                    kind: record.intent,
                    mode: record.mode,
                    receipt: record.receipt,
                    late: record.late,
                    created_unix_ms: record.created_unix_ms,
                })
            })
            .collect()
    }

    #[must_use]
    pub fn local_peer(&self) -> PeerId {
        self.signer.identity().peer_id.clone()
    }

    fn lane(&self, peer: &PeerId) -> Arc<Mutex<FeedPosition>> {
        self.lanes.lane(peer)
    }

    /// The feed positions this link signs against, for any other sender of frames to the same
    /// peers (the receiver admits them all in one chain).
    #[must_use]
    pub fn feeds(&self) -> Arc<FeedLanes> {
        Arc::clone(&self.lanes)
    }

    /// Sign and send one frame on `peer`'s lane. The lane's position is only
    /// advanced by an accepted frame; an unanswered one leaves it to be learned
    /// again from the next hello (the receiver is the authority for it).
    async fn send_frame(
        &self,
        lane: &mut FeedPosition,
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
                lane.next_sequence,
                now.saturating_add(FRAME_TTL_MS),
                id,
                lane.prev_hash.clone(),
                body,
            )
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let sequence = envelope.header.sequence;
        let hash = entry_hash(&envelope.header)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let verdict = self.transport.send_to(peer, envelope).await?;
        if verdict.outcome().is_accepted() {
            *lane = FeedPosition::advanced(sequence, hash);
        }
        Ok(verdict)
    }

    /// [`Self::send_frame`], again at the position the receiver names whenever it refused this
    /// one as a feed-position mismatch: another kind of frame on the same feed (a share frame,
    /// a room frame) moved it, possibly again between the refusal and the retry. The refusal is
    /// made before any ingest, so a later send is the first, not a repeat; the guidance is
    /// followed at most [`GUIDED_RETRIES`] times.
    async fn send_guided(
        &self,
        lane: &mut FeedPosition,
        peer: &PeerId,
        frame: &Frame,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let mut verdict = self.send_frame(lane, peer, frame).await?;
        for _ in 0..GUIDED_RETRIES {
            let Some(next) = verdict.guided_retry(lane) else {
                break;
            };
            *lane = next;
            verdict = self.send_frame(lane, peer, frame).await?;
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
        let verdict = self
            .send_guided(&mut lane, peer, &hello)
            .await
            .map_err(|_| NotSentReason::Preflight)?;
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
        let destination = self
            .negotiate(&request.peer)
            .await
            .map_err(SubmitError::NotSent)?;
        let preflight = SubmitError::NotSent(NotSentReason::Preflight);
        let request_author = request.author.clone();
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
        if matches!(request_author, LocalAuthor::Agent) {
            let mut ring = self.agent_attempts.lock();
            ring.push_back(attempt.clone());
            while ring.len() > MAX_AGENT_SENDS {
                ring.pop_front();
            }
        }
        Ok(Submitted {
            attempt,
            thread,
            message,
        })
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
        let attempt =
            AttemptId::parse(random_id("a-")).map_err(|_| not_sent(NotSentReason::Preflight))?;
        self.attempts
            .begin(&attempt, &item, OBSERVE_HORIZON_MS, || {
                item.ask_handle().map_or(Ok(()), |ask| {
                    self.host
                        .register_ask(ask, OBSERVE_HORIZON_MS)
                        .map_err(|_| NotSentReason::Preflight)
                })
            })
            .map_err(not_sent)?;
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
            lifetime_ms: item_lifetime_cap_ms(item.mode()),
            body: item.body().to_owned(),
        })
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
            self.attempts.finish(
                &attempt,
                DeliveryReceipt::NotSent(NotSentReason::NotAuthorized),
            );
            return;
        }
        let result = self
            .send_guided(&mut lane, &peer, &Frame::Content(content))
            .await;
        drop(lane);
        let receipt = match result {
            Ok(verdict) => {
                if decision_pending_from_verdict(verdict.outcome(), verdict.answer()) {
                    self.attempts.mark_decision_pending(&attempt);
                }
                proof_from_verdict(verdict.outcome(), verdict.answer(), LastConfirmed::Nothing)
            }
            // Failures that provably precede any write (no route, no dial, a
            // refused identity) are `not sent`; a stream failure may have carried
            // bytes and is not.
            Err(PeerTransportError::Send(_)) => DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            Err(_) => DeliveryReceipt::NotSent(NotSentReason::Preflight),
        };
        self.attempts.finish(&attempt, receipt);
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
        self.attempts.observe(attempt, after, wait).await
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

    /// Apply authenticated evidence from `peer` about one of our messages. It
    /// must name a message this session sent to that peer, under both
    /// incarnations and the grant; anything else changes nothing. A receipt
    /// before the attempt is `unknown` advances it; after, it is recorded as late
    /// and never rewrites the unknown.
    pub fn apply_receipt(&self, peer: &PeerId, body: &ReceiptBody) -> bool {
        if body.v != WIRE_VERSION || body.to != self.local_peer().as_str() {
            return false;
        }
        self.attempts.apply_receipt(
            &PrincipalKey::Peer(peer.clone()),
            &ReceiptClaim {
                thread: &body.thread,
                message: &body.message,
                from_incarnation: body.from_incarnation,
                to_incarnation: body.to_incarnation,
                grant: Some(&body.grant),
                receipt: &body.receipt,
            },
        )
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
        self.attempts
            .note_local(&PrincipalKey::Peer(peer.clone()), thread, message, receipt);
    }

    /// Send one receipt about a message `peer` sent us (body-free; it receives no
    /// receipt of its own). Best effort: a receiver that cannot be reached simply
    /// leaves the sender at its last milestone.
    pub async fn send_receipt(&self, peer: &PeerId, body: ReceiptBody) -> bool {
        let lane = self.lane(peer);
        let mut lane = lane.lock().await;
        let frame = Frame::Receipt(body);
        let Ok(verdict) = self.send_guided(&mut lane, peer, &frame).await else {
            return false;
        };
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
    /// The receiver decided, after admission, to refuse this exact signed submission,
    /// and told the sender so definitively (`refused(reason)`). The frame is consumed all
    /// the same: its feed position is committed, so the sender's typed refusal stays true
    /// and a copy of the submission that is still within its frame validity can never be
    /// taken afterwards (an item that ran out while a consent card was open would
    /// otherwise start a new lifetime on the second presentation).
    Spent,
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
        // The frame's validity is taken as signed or not at all: one longer than this
        // receiver will honour is refused, not accepted with a shorter horizon.
        let signed_for_ms = not_after.saturating_sub(now_ms);
        if signed_for_ms > MAX_SIGNED_VALIDITY_MS {
            return Handled::refuse(FrameRefusal::Malformed);
        }
        // How long the item lives is the signed lifetime, not the frame's validity. Zero
        // is no lifetime at all. One above the cap is the sender asking for more than this
        // receiver gives: the receiver's admission cuts it, and never the other way round.
        if content.lifetime_ms == 0 {
            return Handled::refuse(FrameRefusal::Malformed);
        }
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
            valid_for_ms: content.lifetime_ms,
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
                settle: Settle::Spent,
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

#[cfg(test)]
mod agent_send_tests {
    use super::*;
    use crate::adapters::conversation_attempt_store::FileAttemptStore;
    use crate::domain::models::PathObservation;
    use crate::domain::models::conversation_delivery::WatchRefusal;
    use crate::domain::ports::PeerAddress;

    struct Host {
        peer: PeerId,
    }

    #[async_trait]
    impl ConversationHost for Host {
        fn local(&self) -> LocalPrincipal {
            LocalPrincipal::parse("a").unwrap()
        }
        fn incarnation(&self) -> SessionIncarnation {
            SessionIncarnation::from_bytes([1; 16])
        }
        async fn paired(&self, peer: &PeerId) -> Option<PairedPeer> {
            (*peer == self.peer).then(|| PairedPeer {
                alias: "b".into(),
                generation: 1,
                grant: GrantId::parse("g1").unwrap(),
            })
        }
        fn receives_from(&self, _: &PeerId) -> bool {
            true
        }
        fn sends_to(&self, _: &PeerId) -> bool {
            true
        }
        fn agent_may_send(&self, _: &PeerId) -> bool {
            true
        }
        async fn arrival(&self, _: ContentArrival) -> ArrivalVerdict {
            ArrivalVerdict::Unavailable
        }
        fn register_ask(&self, _: AskHandle, _: u64) -> Result<(), RefusalReason> {
            Ok(())
        }
        fn reply_accepted(&self, _: &AskHandle) {}
        async fn peer_revoked(&self, _: &PeerId) {}
        fn reply_wanted(&self) -> Vec<(AskHandle, AskAddressee)> {
            Vec::new()
        }
        fn watch(&self, _: &ReadHandle, _: Option<&Cursor>) -> WatchResult {
            WatchResult::Refused(WatchRefusal::StaleHandle)
        }
    }

    /// Answers a hello with an offer and any content with `queued`.
    struct Queues;

    #[async_trait]
    impl PeerTransport for Queues {
        fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
            PeerAddress::from_bytes(vec![1])
        }
        async fn dial(&self, _: &PeerId) -> Result<(), PeerTransportError> {
            Ok(())
        }
        async fn send_to(
            &self,
            _: &PeerId,
            envelope: AgentEnvelope<Value>,
        ) -> Result<FrameVerdict, PeerTransportError> {
            let answer = if envelope.body["op"] == "hello" {
                Answer::Offer {
                    v: WIRE_VERSION,
                    to: envelope.signer.peer_id.as_str().to_owned(),
                    incarnation: SessionIncarnation::from_bytes([5; 16]),
                    grant: GrantId::parse("g1").unwrap(),
                }
            } else {
                Answer::Verdict {
                    v: WIRE_VERSION,
                    receipt: DeliveryReceipt::Queued,
                }
            };
            Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(answer.encode()))
        }
        fn inbound(
            &self,
        ) -> Result<
            tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>,
            PeerTransportError,
        > {
            Err(PeerTransportError::InboundUnavailable)
        }
        async fn shutdown(&self) -> Result<(), PeerTransportError> {
            Ok(())
        }
    }

    /// Another kind of frame moved the receiver's feed past this sender's idea of it: the
    /// first content frame is refused with the position the receiver will take.
    struct Moved {
        taken: parking_lot::Mutex<Vec<(String, u64, Vec<u8>)>>,
    }

    const MOVED_ONCE: u64 = 40;
    /// ... and again before the retry arrived.
    const MOVED_TO: u64 = 45;

    #[async_trait]
    impl PeerTransport for Moved {
        fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
            PeerAddress::from_bytes(vec![1])
        }
        async fn dial(&self, _: &PeerId) -> Result<(), PeerTransportError> {
            Ok(())
        }
        async fn send_to(
            &self,
            _: &PeerId,
            envelope: AgentEnvelope<Value>,
        ) -> Result<FrameVerdict, PeerTransportError> {
            let op = envelope.body["op"].as_str().unwrap_or_default().to_owned();
            let header = &envelope.header;
            self.taken
                .lock()
                .push((op.clone(), header.sequence, header.prev_hash.clone()));
            if op == "hello" {
                let answer = Answer::Offer {
                    v: WIRE_VERSION,
                    to: envelope.signer.peer_id.as_str().to_owned(),
                    incarnation: SessionIncarnation::from_bytes([5; 16]),
                    grant: GrantId::parse("g1").unwrap(),
                };
                return Ok(
                    FrameVerdict::accepted(PathObservation::Direct).with_answer(answer.encode())
                );
            }
            if header.sequence != MOVED_TO {
                let named = if header.sequence == MOVED_ONCE {
                    MOVED_TO
                } else {
                    MOVED_ONCE
                };
                return Ok(FrameVerdict::refused(
                    FrameRefusal::FeedPositionMismatch,
                    PathObservation::Direct,
                )
                .with_expected(FeedPosition {
                    next_sequence: named,
                    prev_hash: vec![7; crate::domain::models::peer_frame::FEED_ENTRY_HASH_BYTES],
                }));
            }
            let answer = Answer::Verdict {
                v: WIRE_VERSION,
                receipt: DeliveryReceipt::Queued,
            };
            Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(answer.encode()))
        }
        fn inbound(
            &self,
        ) -> Result<
            tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>,
            PeerTransportError,
        > {
            Err(PeerTransportError::InboundUnavailable)
        }
        async fn shutdown(&self) -> Result<(), PeerTransportError> {
            Ok(())
        }
    }

    /// A message whose feed position was overtaken by another kind of frame on the same feed
    /// (a share frame, a room frame) is sent again at the position the receiver names, and again
    /// if that moved too: it is not left unknown for good, and each send is the first frame, not
    /// a repeat.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_content_frame_refused_for_its_feed_position_follows_the_named_one_each_time() {
        let store = tempfile::tempdir().unwrap();
        let peer = PeerId::from_public_key(&[2; 32]).unwrap();
        let moved = Arc::new(Moved {
            taken: parking_lot::Mutex::new(Vec::new()),
        });
        let link = ConversationLink::new(
            moved.clone(),
            AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32])),
            Arc::new(Host { peer: peer.clone() }),
            Arc::new(FileAttemptStore::open(store.path()).unwrap()),
            || chrono::Utc::now().timestamp_millis(),
        );
        let sent = link
            .submit_request(request(&peer, LocalAuthor::Writer, "hello there"))
            .await
            .expect("sent");
        let observed = link
            .observe(&sent.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(observed.events[0].receipt, DeliveryReceipt::Queued);
        let taken = moved.taken.lock().clone();
        let content: Vec<_> = taken.iter().filter(|frame| frame.0 != "hello").collect();
        assert_eq!(
            content.len(),
            3,
            "refused twice, sent a third time: {taken:?}"
        );
        assert_eq!((content[1].1, content[2].1), (MOVED_ONCE, MOVED_TO));
        assert_eq!(
            content[2].2,
            vec![7; crate::domain::models::peer_frame::FEED_ENTRY_HASH_BYTES]
        );
    }

    /// Accepts everything and remembers the sequence of each frame, as `Queues` answers.
    struct Sequences {
        inner: Queues,
        seen: parking_lot::Mutex<Vec<u64>>,
    }

    #[async_trait]
    impl PeerTransport for Sequences {
        fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
            self.inner.local_address()
        }
        async fn dial(&self, peer: &PeerId) -> Result<(), PeerTransportError> {
            self.inner.dial(peer).await
        }
        async fn send_to(
            &self,
            peer: &PeerId,
            envelope: AgentEnvelope<Value>,
        ) -> Result<FrameVerdict, PeerTransportError> {
            self.seen.lock().push(envelope.header.sequence);
            self.inner.send_to(peer, envelope).await
        }
        fn inbound(
            &self,
        ) -> Result<
            tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>,
            PeerTransportError,
        > {
            self.inner.inbound()
        }
        async fn shutdown(&self) -> Result<(), PeerTransportError> {
            self.inner.shutdown().await
        }
    }

    /// The link signs against the positions it shares ([`ConversationLink::feeds`]): a frame
    /// another kind of sender put on the chain is followed, not collided with.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_link_signs_after_a_frame_another_sender_put_on_the_shared_chain() {
        let store = tempfile::tempdir().unwrap();
        let peer = PeerId::from_public_key(&[2; 32]).unwrap();
        let transport = Arc::new(Sequences {
            inner: Queues,
            seen: parking_lot::Mutex::new(Vec::new()),
        });
        let link = ConversationLink::new(
            transport.clone(),
            AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32])),
            Arc::new(Host { peer: peer.clone() }),
            Arc::new(FileAttemptStore::open(store.path()).unwrap()),
            || chrono::Utc::now().timestamp_millis(),
        );
        *link.feeds().lane(&peer).lock().await = FeedPosition::advanced(
            9,
            vec![3; crate::domain::models::peer_frame::FEED_ENTRY_HASH_BYTES],
        );
        let sent = link
            .submit_request(request(&peer, LocalAuthor::Writer, "after the share frame"))
            .await
            .expect("sent");
        link.observe(&sent.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            *transport.seen.lock(),
            vec![10, 11],
            "hello, then the content"
        );
    }

    fn request(peer: &PeerId, author: LocalAuthor, body: &str) -> SendRequest {
        SendRequest {
            peer: peer.clone(),
            author,
            thread: None,
            intent: DeliveryIntent::Ask(AskAddressee::Agent),
            mode: DeliveryMode::Steer,
            body: body.to_owned(),
        }
    }

    /// Only the model's sends are remembered, once each, with peer, message, kind and mode
    /// and no text; the record they read from carries what became of each.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_model_send_is_recorded_once_with_peer_message_kind_mode_and_no_body() {
        let store = tempfile::tempdir().unwrap();
        let peer = PeerId::from_public_key(&[2; 32]).unwrap();
        let link = ConversationLink::new(
            Arc::new(Queues),
            AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32])),
            Arc::new(Host { peer: peer.clone() }),
            Arc::new(FileAttemptStore::open(store.path()).unwrap()),
            || chrono::Utc::now().timestamp_millis(),
        );
        assert!(link.recent_agent_sends(8).is_empty());

        // The operator's own send is not the model's.
        let own = link
            .submit_request(request(&peer, LocalAuthor::Writer, "OPERATOR-TEXT"))
            .await
            .expect("sent");
        assert!(link.recent_agent_sends(8).is_empty());

        let model = link
            .submit_request(request(&peer, LocalAuthor::Agent, "MODEL-SECRET-TEXT"))
            .await
            .expect("sent");
        // Its receipts arrive on the same record the display reads.
        let observed = link
            .observe(&model.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(observed.events[0].receipt, DeliveryReceipt::Queued);
        let sends = link.recent_agent_sends(8);
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!(sends[0].peer, peer);
        assert_eq!(sends[0].message, model.message);
        assert_ne!(sends[0].message, own.message);
        assert_eq!(sends[0].kind, AttemptIntent::Ask);
        assert_eq!(sends[0].mode, DeliveryMode::Steer);
        assert_eq!(sends[0].receipt, Some(DeliveryReceipt::Queued));
        assert!(!format!("{sends:?}").contains("MODEL-SECRET-TEXT"));

        // Bounded: only the newest few are kept.
        for _ in 0..MAX_AGENT_SENDS + 2 {
            link.submit_request(request(&peer, LocalAuthor::Agent, "more"))
                .await
                .expect("sent");
        }
        let sends = link.recent_agent_sends(100);
        assert_eq!(sends.len(), MAX_AGENT_SENDS);
        assert_eq!(link.recent_agent_sends(2).len(), 2);
    }
}

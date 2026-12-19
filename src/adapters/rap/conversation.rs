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
    DeliveryMode, DeliveryReceipt, DestinationBinding, ItemParts, LastConfirmed, LocalAuthor,
    LocalPrincipal, MessageId, NotSentReason, Origin, Principal, ReadHandle, RefusalReason,
    SendHandle, SessionIncarnation, ThreadId, WatchResult,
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
/// Attempts this process keeps observable; a live uncertainty is never evicted.
const MAX_TRACKED: usize = 256;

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
    },
    Verdict {
        v: u32,
        receipt: DeliveryReceipt,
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
    pub body: String,
    /// How long, on this host's clock, the signed envelope stays valid.
    pub valid_for_ms: u64,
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
    /// The pairing with `peer` was revoked (the 26.2 revoke event reached this
    /// session): pending work from or for that peer is refused now, and the
    /// generations seen so far can no longer deliver anything.
    fn peer_revoked(&self, peer: &PeerId);
    /// Asks addressed to this side still waiting for a reply.
    fn reply_wanted(&self) -> Vec<(AskHandle, AskAddressee)>;
    fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult;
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
        (FrameOutcome::Refused(FrameRefusal::NotAdmitted), _) => {
            DeliveryReceipt::Refused(RefusalReason::Revoked)
        }
        (FrameOutcome::Refused(FrameRefusal::Expired), _) => {
            DeliveryReceipt::Refused(RefusalReason::Expired)
        }
        _ => DeliveryReceipt::Unknown(last),
    }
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

struct Lane {
    position: FeedPosition,
}

struct Tracked {
    peer: PeerId,
    source: SessionIncarnation,
    destination: SessionIncarnation,
    thread: ThreadId,
    message: MessageId,
    events: Vec<Observed>,
    terminal: bool,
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
    changed: Notify,
    counter: AtomicU64,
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
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            transport,
            signer,
            host,
            store,
            wall_ms: Arc::new(wall_ms),
            lanes: parking_lot::Mutex::new(HashMap::new()),
            attempts: parking_lot::Mutex::new(Attempts::default()),
            changed: Notify::new(),
            counter: AtomicU64::new(0),
        })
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
            Some(Answer::Offer { v, to, incarnation })
                if v == WIRE_VERSION && to == self.local_peer().as_str() =>
            {
                Ok(DestinationBinding {
                    principal: Principal::Paired {
                        peer: peer.clone(),
                        pair_generation: paired.generation,
                    },
                    incarnation,
                })
            }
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
        let content = self.content_of(&peer, &item).map_err(not_sent)?;
        let now_unix = u64::try_from((self.wall_ms)()).unwrap_or(0);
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
            while attempts.by_id.len() >= MAX_TRACKED {
                let Some(victim) = attempts
                    .order
                    .iter()
                    .position(|id| attempts.by_id.get(id).is_some_and(|t| t.terminal))
                else {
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
                    source: item.source_incarnation(),
                    destination: item.destination().incarnation,
                    thread: item.thread().clone(),
                    message: item.message().clone(),
                    events: Vec::new(),
                    terminal: false,
                },
            );
        }
        let link = self
            .me
            .upgrade()
            .ok_or(not_sent(NotSentReason::Preflight))?;
        let id = attempt.clone();
        tokio::spawn(async move { link.dispatch(id, peer, content).await });
        Ok(attempt)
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
        Ok(ContentBody {
            v: WIRE_VERSION,
            to: peer.as_str().to_owned(),
            thread: item.thread().clone(),
            message: item.message().clone(),
            intent,
            mode: item.mode(),
            from_incarnation: item.source_incarnation(),
            to_incarnation: item.destination().incarnation,
            body: item.body().to_owned(),
        })
    }

    /// Record a receipt: durable first, then observable.
    fn finish(&self, attempt: &AttemptId, receipt: DeliveryReceipt) {
        self.record(attempt, AttemptUpdate::Receipt(receipt));
    }

    fn record(&self, attempt: &AttemptId, update: AttemptUpdate) {
        let Ok(stored) = self.store.update(attempt, update.clone()) else {
            return;
        };
        let (receipt, late) = match update {
            AttemptUpdate::Receipt(receipt) => (receipt, false),
            AttemptUpdate::Late(receipt) => (receipt, true),
        };
        let mut attempts = self.attempts.lock();
        if let Some(tracked) = attempts.by_id.get_mut(attempt) {
            tracked.terminal = !late
                && stored
                    .receipt
                    .as_ref()
                    .is_some_and(|r| r.is_terminal() || matches!(r, DeliveryReceipt::Unknown(_)));
            tracked.events.push(Observed { receipt, late });
        }
        drop(attempts);
        self.changed.notify_waiters();
    }

    async fn dispatch(self: Arc<Self>, attempt: AttemptId, peer: PeerId, content: ContentBody) {
        let lane = self.lane(&peer);
        let mut lane = lane.lock().await;
        let result = self
            .send_frame(&mut lane, &peer, &Frame::Content(content))
            .await;
        drop(lane);
        let receipt = match result {
            Ok(verdict) => {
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
                    });
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let attempts = self.attempts.lock();
                let tracked = attempts.by_id.get(attempt)?;
                return Some(Observation {
                    events: tracked.events[after.min(tracked.events.len())..].to_vec(),
                    next: tracked.events.len(),
                    terminal: tracked.terminal,
                });
            }
        }
    }

    /// The 26.2 revoke event for `peer` reached this session: nothing pending from
    /// or for it survives, and a late frame of the revoked generation is refused.
    pub fn peer_revoked(&self, peer: &PeerId) {
        self.host.peer_revoked(peer);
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
            DeliveryReceipt::Queued
            | DeliveryReceipt::Held(_)
            | DeliveryReceipt::Admitted
            | DeliveryReceipt::Answered(_)
            | DeliveryReceipt::Refused(_) => body.receipt.clone(),
            // `not sent` and `unknown` are conclusions only the sender can draw.
            DeliveryReceipt::NotSent(_) | DeliveryReceipt::Unknown(_) => return false,
        };
        let Some(attempt) = self.attempt_for(peer, &body.thread, &body.message) else {
            return false;
        };
        {
            let attempts = self.attempts.lock();
            let Some(tracked) = attempts.by_id.get(&attempt) else {
                return false;
            };
            if tracked.source != body.to_incarnation || tracked.destination != body.from_incarnation
            {
                return false;
            }
        }
        match self.store.get(&attempt).and_then(|record| record.receipt) {
            Some(DeliveryReceipt::Unknown(_)) => {
                self.record(&attempt, AttemptUpdate::Late(evidence))
            }
            Some(r) if r.is_terminal() => {}
            _ => self.record(&attempt, AttemptUpdate::Receipt(evidence)),
        }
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
        match self.store.get(&attempt).and_then(|record| record.receipt) {
            Some(DeliveryReceipt::Unknown(_)) => {
                self.record(&attempt, AttemptUpdate::Late(receipt))
            }
            Some(r) if r.is_terminal() => {}
            _ => self.record(&attempt, AttemptUpdate::Receipt(receipt)),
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
    /// The outcome is still being decided (a consent card is open). The task
    /// resolves to whether the frame was taken.
    Later(tokio::task::JoinHandle<bool>),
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
        }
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
                self.content(peer, paired, content, envelope.header.not_after, now_ms)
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
    ) -> Handled {
        if content.v != WIRE_VERSION
            || content.to != self.link.local_peer().as_str()
            || !self.host.receives_from(&peer)
        {
            return Handled::refuse(FrameRefusal::Malformed);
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
        let valid_for = u64::try_from(not_after.saturating_sub(now_ms)).unwrap_or(0);
        let arrival = ContentArrival {
            peer: peer.clone(),
            paired,
            intent,
            thread: content.thread.clone(),
            message: content.message.clone(),
            mode: content.mode,
            source_incarnation: content.from_incarnation,
            destination_incarnation: content.to_incarnation,
            body: content.body,
            valid_for_ms: valid_for.min(u64::try_from(2 * FRAME_TTL_MS).unwrap_or(u64::MAX)),
        };
        let (tx, mut rx) = oneshot::channel();
        let host = Arc::clone(&self.host);
        let link = Arc::clone(&self.link);
        let issuer = host.incarnation();
        let task = tokio::spawn(async move {
            let verdict = host.arrival(arrival).await;
            let taken = matches!(verdict, ArrivalVerdict::Decided { .. });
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
                    link.send_receipt(
                        &peer,
                        ReceiptBody {
                            v: WIRE_VERSION,
                            to: peer.as_str().to_owned(),
                            thread: content.thread,
                            message: content.message,
                            from_incarnation: issuer,
                            to_incarnation: content.from_incarnation,
                            receipt,
                        },
                    )
                    .await;
                }
            }
            taken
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
            None => Handled {
                reply: FrameReply::refused(FrameRefusal::Unavailable),
                settle: Settle::Later(task),
            },
        }
    }
}

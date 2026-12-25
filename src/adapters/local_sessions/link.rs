//! A local session's two ends of the conversation: the sender ([`LocalLink`]) and the
//! door of the receiver ([`LocalInbox`]) (Story 27.1 slice 2, ADR-27-1-01, ADR-27-1-02).
//!
//! The sender looks the target up by selector in the verified registry, requires the
//! operator's send-target choice for an agent author, builds the item with this
//! session's principal and incarnation, registers an outbound ask, makes the durable
//! attempt, and only then writes the content frame, once. Nothing is ever resent: a
//! lost connection after the frame is `unknown`, and later authenticated evidence is
//! recorded as late.
//!
//! The inbox turns a verified frame into a [`LocalArrival`] for the session's one
//! receiver. Identity comes from the verified registration the listener opened, never
//! from the frame.

use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rand_core::{OsRng, RngCore};

use super::exchange::{self, NotWritten, Outcome};
use super::registry::{self, Incarnation};
use super::server::{MeshInbox, VerifiedSession};
use super::wire::{self, ContentAnswer, ContentFrame, FrameIntent, ParentRef, ReceiptFrame};
use crate::adapters::conversation::attempts::{AttemptTracker, Observation, ReceiptClaim};
use crate::adapters::conversation::receiver::{
    Admission, ConversationReceiver, LOCAL_ITEM_LIFETIME_MS, LocalArrival, LocalIntent,
};
use crate::adapters::conversation::scheduler::ConversationScheduler;
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, AttemptId, AttemptIntent, ConversationItem, DeliveryIntent,
    DeliveryMode, DeliveryReceipt, DestinationBinding, HeldReason, ItemParts, LastConfirmed,
    LocalAuthor, LocalPrincipal, MessageId, NotSentReason, Origin, Principal, PrincipalKey,
    QuotaScope, RefusalReason, SessionIncarnation, ThreadId,
};
use crate::domain::ports::conversation_delivery::SubmitError;
use crate::domain::services::conversation_mailbox::{Boundary, IngestOutcome};

/// How long past the item's own lifetime the sender keeps observing an attempt, so that the
/// receiver's `refused: expired`, which can only follow the item's end, still reaches the
/// record. The item and its ask stay at [`LOCAL_ITEM_LIFETIME_MS`].
pub const OBSERVE_GRACE_MS: u64 = 120_000;

/// How many of its own newest sends a session shows.
pub const MAX_RECENT_SENDS: usize = 8;

/// What kind of message a send was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendKind {
    Text,
    Ask,
    Reply,
}

/// One of this session's own recent sends, body-free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentSend {
    /// The display ID of the target: the first characters of its selector, nothing else.
    pub target: String,
    pub thread: ThreadId,
    pub message: MessageId,
    pub kind: SendKind,
    /// The latest receipt of the record; `None` while no verdict is known.
    pub receipt: Option<DeliveryReceipt>,
    /// Evidence that arrived after the attempt turned `unknown`.
    pub late: Option<DeliveryReceipt>,
}

impl RecentSend {
    /// The quota that parked the message, where the receiver said so.
    #[must_use]
    pub fn limiting_scope(&self) -> Option<QuotaScope> {
        match self.receipt {
            Some(DeliveryReceipt::Held(HeldReason::WakeLimit { scope, .. })) => Some(scope),
            _ => None,
        }
    }

    /// The last receipt in fixed words.
    #[must_use]
    pub fn words(&self) -> String {
        receipt_words(self.receipt.as_ref())
    }
}

/// A receipt in words, naming no path, PID, scope or key: the repository's one table
/// (`conversation::words`), and "no answer yet" while there is no receipt.
#[must_use]
pub fn receipt_words(receipt: Option<&DeliveryReceipt>) -> String {
    receipt.map_or_else(
        || "no answer yet".to_owned(),
        crate::adapters::conversation::words::receipt_words,
    )
}

/// How many characters of a selector the writer sees as a session's display ID.
const DISPLAY_ID_CHARS: usize = 8;

/// The identity this session serves under: the current incarnation, and those a
/// replacement has just ended until the receipts for their retired items were told (a
/// receipt is signed by the incarnation it speaks for, and its registration must stand).
#[derive(Default)]
pub struct SessionIdentity {
    slots: parking_lot::Mutex<Slots>,
}

#[derive(Default)]
struct Slots {
    current: Option<Arc<Incarnation>>,
    ended: Vec<Arc<Incarnation>>,
}

impl SessionIdentity {
    #[must_use]
    pub fn new(current: Arc<Incarnation>) -> Self {
        Self {
            slots: parking_lot::Mutex::new(Slots {
                current: Some(current),
                ended: Vec::new(),
            }),
        }
    }

    /// The incarnation this session sends as; `None` while it is not published.
    #[must_use]
    pub fn current(&self) -> Option<Arc<Incarnation>> {
        self.slots.lock().current.clone()
    }

    /// The held incarnation that is `session`: the current one or one just ended.
    #[must_use]
    pub fn for_session(&self, session: SessionIncarnation) -> Option<Arc<Incarnation>> {
        let slots = self.slots.lock();
        slots
            .current
            .iter()
            .chain(&slots.ended)
            .find(|held| held.session() == session)
            .cloned()
    }

    /// A replacement: the current incarnation, if any, is now one that ended, and `next`
    /// (none when the new one could not be published) the current. Returns the one that
    /// ended.
    pub fn replace(&self, next: Option<Arc<Incarnation>>) -> Option<Arc<Incarnation>> {
        let mut slots = self.slots.lock();
        let ended = std::mem::replace(&mut slots.current, next);
        if let Some(ended) = &ended {
            slots.ended.push(Arc::clone(ended));
        }
        ended
    }

    /// Let go of an incarnation a replacement ended.
    pub fn forget(&self, session: SessionIncarnation) {
        self.slots
            .lock()
            .ended
            .retain(|held| held.session() != session);
    }
}

/// What a session sends. The target is the selector `list_sessions` showed.
#[derive(Clone, Debug)]
pub struct LocalSend {
    pub target: String,
    pub author: LocalAuthor,
    pub thread: Option<ThreadId>,
    pub intent: DeliveryIntent,
    pub mode: DeliveryMode,
    pub body: String,
}

/// What a send accepted: the attempt to observe, and the identifiers of the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalSubmitted {
    pub attempt: AttemptId,
    pub thread: ThreadId,
    pub message: MessageId,
}

/// The sender of one local session.
pub struct LocalLink {
    me: std::sync::Weak<Self>,
    receiver: Arc<ConversationReceiver>,
    registry: Arc<File>,
    identity: Arc<SessionIdentity>,
    scope: LocalPrincipal,
    attempts: Arc<AttemptTracker>,
}

fn random_id(prefix: &str) -> String {
    let mut bytes = [0_u8; 8];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}

fn selector_of(session: SessionIncarnation) -> String {
    hex::encode(session.as_bytes())
}

fn not_sent(reason: NotSentReason) -> SubmitError {
    SubmitError::NotSent(reason)
}

impl LocalLink {
    /// `registry` is the verified registry root the target registrations are opened in;
    /// `scope` is this session's own principal; `attempts` the tracker its sender record
    /// shares with the paired link.
    #[must_use]
    pub fn new(
        receiver: Arc<ConversationReceiver>,
        registry: Arc<File>,
        identity: Arc<SessionIdentity>,
        scope: LocalPrincipal,
        attempts: Arc<AttemptTracker>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            receiver,
            registry,
            identity,
            scope,
            attempts,
        })
    }

    /// The first characters of a selector: the display ID the writer reads.
    #[must_use]
    pub fn display_id(selector: &str) -> String {
        selector.chars().take(DISPLAY_ID_CHARS).collect()
    }

    /// Send one message. Returns once the attempt is durable and tracked; the one write
    /// happens on its own task and its outcome arrives through [`Self::observe`].
    ///
    /// # Errors
    /// [`SubmitError::NotSent`] with a reason when nothing was written: no target
    /// registration (never listed, or replaced since: list again), this session's own
    /// scope, a target the writer did not select for an agent author, a reply that is not
    /// one of ours, or a record that cannot be made durable.
    pub async fn submit(&self, request: LocalSend) -> Result<LocalSubmitted, SubmitError> {
        let own = self
            .identity
            .current()
            .ok_or(not_sent(NotSentReason::Preflight))?;
        let target = registry::open_entry(&self.registry, &request.target)
            .map_err(|_| not_sent(NotSentReason::Preflight))?;
        let destination = target.scope.clone();
        if destination == self.scope {
            return Err(not_sent(NotSentReason::NotAuthorized));
        }
        let target_session = wire::decode_hex::<16>(&request.target)
            .map(SessionIncarnation::from_bytes)
            .ok_or(not_sent(NotSentReason::Preflight))?;
        if !matches!(request.author, LocalAuthor::Writer)
            && !self.receiver.target_allowed(&destination, target_session)
        {
            return Err(not_sent(NotSentReason::NotAuthorized));
        }
        let preflight = not_sent(NotSentReason::Preflight);
        let frame_intent = match &request.intent {
            DeliveryIntent::Text => FrameIntent::Text,
            DeliveryIntent::Ask(addressee) => FrameIntent::Ask(*addressee),
            DeliveryIntent::Reply(parent) => {
                // A reply goes to the session that asked, from the session that was asked.
                if parent.asker != Principal::Local(destination.clone())
                    || parent.asker_incarnation != target_session
                    || parent.addressee != Principal::Local(self.scope.clone())
                    || parent.addressee_incarnation != own.session()
                {
                    return Err(preflight);
                }
                FrameIntent::Reply(ParentRef {
                    thread: parent.thread.clone(),
                    message: parent.message.clone(),
                    asker_incarnation: parent.asker_incarnation,
                    addressee_incarnation: parent.addressee_incarnation,
                })
            }
        };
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
            origin: Origin::local(request.author, self.scope.clone()),
            source_incarnation: own.session(),
            destination: DestinationBinding {
                principal: Principal::Local(destination),
                incarnation: target_session,
                grant: None,
            },
            body: request.body,
        })
        .map_err(|_| preflight.clone())?;
        let frame = ContentFrame {
            thread: thread.clone(),
            message: message.clone(),
            mode: item.mode(),
            intent: frame_intent,
            from_incarnation: own.session(),
            to_incarnation: target_session,
            lifetime_ms: LOCAL_ITEM_LIFETIME_MS,
            body: item.body().to_owned(),
        };
        let attempt = AttemptId::parse(random_id("a-")).map_err(|_| preflight.clone())?;
        // The durable, body-free record goes down first, and the ask (if it is one) is
        // registered for as long as the record observes it.
        self.attempts
            .begin(
                &attempt,
                &item,
                LOCAL_ITEM_LIFETIME_MS + OBSERVE_GRACE_MS,
                || {
                    item.ask_handle().map_or(Ok(()), |ask| {
                        let now = self.receiver.now_ms();
                        self.receiver
                            .with_mailbox(|mailbox| {
                                mailbox.register_outbound_ask(
                                    ask,
                                    now.saturating_add(LOCAL_ITEM_LIFETIME_MS),
                                    now,
                                )
                            })
                            .map_err(|_| NotSentReason::Preflight)
                    })
                },
            )
            .map_err(not_sent)?;
        let link = self.me.upgrade().ok_or(preflight)?;
        let id = attempt.clone();
        tokio::spawn(async move {
            link.dispatch(id, own, request.target, frame).await;
        });
        Ok(LocalSubmitted {
            attempt,
            thread,
            message,
        })
    }

    /// The one write of one attempt. The outcome is the attempt's receipt; nothing is
    /// retried, whatever it was.
    async fn dispatch(
        self: Arc<Self>,
        attempt: AttemptId,
        own: Arc<Incarnation>,
        target: String,
        frame: ContentFrame,
    ) {
        // The session may have been replaced since `submit`: nothing has left this host,
        // and the ended incarnation must not send.
        if self.identity.current().map(|now| now.session()) != Some(own.session()) {
            self.attempts
                .finish(&attempt, DeliveryReceipt::NotSent(NotSentReason::Preflight));
            return;
        }
        let receipt = match exchange::send_content(&self.registry, &own, &target, &frame).await {
            Outcome::NotWritten(NotWritten::Credentials) => {
                DeliveryReceipt::NotSent(NotSentReason::NotAuthorized)
            }
            Outcome::NotWritten(_) => DeliveryReceipt::NotSent(NotSentReason::Preflight),
            // The verdict a receiver can give at once. Anything else it claims is not
            // something an immediate answer can establish: the attempt stays unknown.
            Outcome::Answered(ContentAnswer { receipt }) => match receipt {
                DeliveryReceipt::Queued
                | DeliveryReceipt::Held(_)
                | DeliveryReceipt::Refused(_) => receipt,
                _ => DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            },
            Outcome::Unknown => DeliveryReceipt::Unknown(LastConfirmed::Nothing),
        };
        self.attempts.finish(&attempt, receipt);
    }

    /// Follow one attempt: events after `after`, waiting up to `wait` for news.
    pub async fn observe(
        &self,
        attempt: &AttemptId,
        after: usize,
        wait: Duration,
    ) -> Option<Observation> {
        self.attempts.observe(attempt, after, wait).await
    }

    /// This session's own newest sends to local sessions, newest first, at most
    /// [`MAX_RECENT_SENDS`]: who (display ID only), which thread and message, and the last
    /// receipt. No body and nothing more than the display ID of a target.
    #[must_use]
    pub fn recent_sends(&self) -> Vec<RecentSend> {
        self.attempts
            .recent_local(MAX_RECENT_SENDS)
            .into_iter()
            .map(|record| RecentSend {
                target: Self::display_id(&selector_of(record.destination.incarnation)),
                thread: record.thread,
                message: record.message,
                kind: match record.intent {
                    AttemptIntent::Text => SendKind::Text,
                    AttemptIntent::Ask => SendKind::Ask,
                    AttemptIntent::Reply { .. } => SendKind::Reply,
                },
                receipt: record.receipt,
                late: record.late,
            })
            .collect()
    }

    /// The asks of the session `selector` currently names that still wait for this
    /// session's reply. Empty when the selector names no live registration.
    #[must_use]
    pub fn open_asks_from(&self, selector: &str) -> Vec<(AskHandle, AskAddressee)> {
        let Ok(entry) = registry::open_entry(&self.registry, selector) else {
            return Vec::new();
        };
        let Some(session) = wire::decode_hex::<16>(selector).map(SessionIncarnation::from_bytes)
        else {
            return Vec::new();
        };
        let asker = Principal::Local(entry.scope);
        self.receiver
            .with_mailbox(|mailbox| mailbox.reply_wanted())
            .into_iter()
            .filter(|(handle, _)| handle.asker == asker && handle.asker_incarnation == session)
            .collect()
    }

    /// Tell the session `frame` names as its receiver what became of its message. One
    /// attempt, no retry; `true` only when the receipt was accepted.
    pub async fn tell(&self, frame: &ReceiptFrame) -> bool {
        let Some(own) = self.identity.for_session(frame.from_incarnation) else {
            return false;
        };
        let target = selector_of(frame.to_incarnation);
        matches!(
            exchange::send_receipt(&self.registry, &own, &target, frame).await,
            Outcome::Answered(true)
        )
    }
}

/// Settle the sender record's ask `ask` in `thread` as answered by `reply`, which the
/// session `peer` sent and this session's mailbox accepted (at once, or when the writer
/// released it).
pub fn note_answered(
    attempts: &AttemptTracker,
    peer: &LocalPrincipal,
    thread: &ThreadId,
    ask: &MessageId,
    reply: &MessageId,
) {
    attempts.note_local(
        &PrincipalKey::Local(peer.clone()),
        thread,
        ask,
        DeliveryReceipt::Answered(reply.clone()),
    );
}

/// The receiver's door for verified local frames.
pub struct LocalInbox {
    receiver: Arc<ConversationReceiver>,
    scheduler: Arc<ConversationScheduler>,
    attempts: Arc<AttemptTracker>,
}

impl LocalInbox {
    #[must_use]
    pub fn new(
        receiver: Arc<ConversationReceiver>,
        scheduler: Arc<ConversationScheduler>,
        attempts: Arc<AttemptTracker>,
    ) -> Arc<Self> {
        Arc::new(Self {
            receiver,
            scheduler,
            attempts,
        })
    }
}

/// What the sender is told about a decision of the receiver.
fn answer_of(admission: Admission) -> (DeliveryReceipt, bool) {
    match admission {
        Admission::Decided(IngestOutcome::Accepted { receipt, .. }) => (receipt, true),
        Admission::Decided(IngestOutcome::Duplicate(receipt)) => (receipt, false),
        Admission::Decided(IngestOutcome::Refused(reason)) => {
            (DeliveryReceipt::Refused(reason), false)
        }
        // The session refuses local sessions, or has no principal to receive as.
        Admission::NotAccepted => (
            DeliveryReceipt::Refused(RefusalReason::ConsentDeclined),
            false,
        ),
        Admission::Revoked => (DeliveryReceipt::Refused(RefusalReason::Revoked), false),
        // Neither a consent card nor a malformed arrival has an effect to report.
        Admission::ConsentUnavailable(_) | Admission::Malformed => {
            (DeliveryReceipt::Refused(RefusalReason::NotAdmitted), false)
        }
    }
}

#[async_trait]
impl MeshInbox for LocalInbox {
    async fn content(&self, from: VerifiedSession, frame: ContentFrame) -> ContentAnswer {
        let intent = match frame.intent {
            FrameIntent::Text => LocalIntent::Text,
            FrameIntent::Ask(addressee) => LocalIntent::Ask(addressee),
            FrameIntent::Reply(parent) => LocalIntent::Reply {
                thread: parent.thread,
                message: parent.message,
                asker_incarnation: parent.asker_incarnation,
                addressee_incarnation: parent.addressee_incarnation,
            },
        };
        let admission = self.receiver.admit_local(LocalArrival {
            source: from.scope.clone(),
            display_id: LocalLink::display_id(&from.selector),
            thread: frame.thread,
            message: frame.message,
            mode: frame.mode,
            source_incarnation: frame.from_incarnation,
            destination_incarnation: frame.to_incarnation,
            body: frame.body,
            lifetime_ms: frame.lifetime_ms,
            arrived: std::time::Instant::now(),
            intent,
        });
        // An accepted reply that consumed our ask settles this side's own record.
        if let Admission::Decided(IngestOutcome::Accepted {
            answered: Some(settled),
            ..
        }) = &admission
        {
            note_answered(
                &self.attempts,
                &from.scope,
                &settled.ask.thread,
                &settled.ask.message,
                &settled.reply,
            );
        }
        let (receipt, accepted) = answer_of(admission);
        if accepted {
            let scheduler = Arc::clone(&self.scheduler);
            tokio::spawn(async move {
                scheduler.run(Boundary::Idle).await;
            });
        }
        ContentAnswer { receipt }
    }

    async fn receipt(&self, from: VerifiedSession, frame: ReceiptFrame) -> bool {
        self.attempts.apply_receipt(
            &PrincipalKey::Local(from.scope),
            &ReceiptClaim {
                thread: &frame.thread,
                message: &frame.message,
                from_incarnation: frame.from_incarnation,
                to_incarnation: frame.to_incarnation,
                grant: None,
                receipt: &frame.receipt,
            },
        )
    }
}

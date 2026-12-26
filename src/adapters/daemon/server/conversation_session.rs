//! The daemon session's one conversation receiver (Story 27.5, ADR-27-1-02 §1).
//!
//! The session owns one receiver, one pair of wake meters and one scheduler, and whatever
//! carries a message (a paired peer now; a local session or an owned child later) is a
//! front door to it. [`AttachServer::conversation_session`] is the only way to get it: the
//! first call composes it, every later call, from any caller and under any race, returns
//! the same one. The writer's held-message surface is part of the session, so it exists
//! exactly when the receiver does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use super::AttachServer;
use super::conversation_surface::{AnsweredHook, ConversationSurface};
use super::rap_inbound::DaemonSessionTurns;
use crate::adapters::conversation::attempts::{AttemptTracker, MAX_TRACKED_ATTEMPTS};
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::conversation::scheduler::ConversationScheduler;
#[cfg(any(target_os = "linux", feature = "p2p"))]
use crate::adapters::daemon::receipt_publisher::ReceiptPublisher;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, LocalPrincipal, MessageId, PrincipalKey, SessionIncarnation, ThreadId,
    UnservedKind,
};
use crate::domain::ports::conversation_delivery::AttemptStore;
use crate::domain::services::conversation_mailbox::Boundary;

/// Tells a paired sender's own record that a released reply consumed its ask:
/// `(peer, thread, ask, reply)`.
pub type PairedAnswers = Arc<dyn Fn(&PeerId, &ThreadId, &MessageId, &MessageId) + Send + Sync>;

/// Tells a local session's sender record that a released reply consumed its ask:
/// `(session, thread, ask, reply)`.
pub type LocalAnswers =
    Arc<dyn Fn(&LocalPrincipal, &ThreadId, &MessageId, &MessageId) + Send + Sync>;

/// Told, after a replacement of the session has opened its successor and outside every
/// receiver lock, which incarnation that is: whoever publishes the session's identity
/// publishes it again.
pub type SessionReplaced = Arc<dyn Fn(SessionIncarnation) + Send + Sync>;

/// Told, at the first step of replacing the session and before any successor exists, that
/// every guest link minted in this incarnation is over. The listener ends its grants and
/// returns; it does not wait on the network.
pub type ShareRetired = Arc<dyn Fn() + Send + Sync>;

/// The daemon's receiving conversation: the receiver whose hook scopes every turn
/// and the scheduler that acts around them.
pub(super) struct ConversationSession {
    pub(super) receiver: Arc<ConversationReceiver>,
    pub(super) scheduler: Arc<ConversationScheduler>,
    /// Whether the paired composition (wire, link, tool, publisher) has claimed this
    /// session. It composes once; the receiver is shared.
    paired: AtomicBool,
    answers: Arc<OnceLock<PairedAnswers>>,
    local_answers: Arc<OnceLock<LocalAnswers>>,
    /// The one tracker of this session's sent attempts, shared by the paired and the
    /// local link: the sender record has one owner, so it has one tracker.
    attempts: parking_lot::Mutex<Option<Arc<AttemptTracker>>>,
    /// The one receipt publisher, spawned by the first front door that sends receipts.
    #[cfg(any(target_os = "linux", feature = "p2p"))]
    publisher: OnceLock<Arc<ReceiptPublisher>>,
    replaced: OnceLock<SessionReplaced>,
    share_retired: OnceLock<ShareRetired>,
    /// The local sessions' sender, kept for as long as the session: the writer's reply
    /// and the model's tool both send through it.
    #[cfg(target_os = "linux")]
    local_link: OnceLock<Arc<crate::adapters::local_sessions::link::LocalLink>>,
    /// What this session's model has sent to paired peers, read from the paired link.
    agent_sends: OnceLock<AgentSends>,
}

/// Reads the newest sends of the session's model to paired peers (body-free).
pub type AgentSends = Arc<dyn Fn() -> Vec<crate::adapters::rap::AgentSend> + Send + Sync>;

/// The answered hook of the writer's surface. A paired peer's record is told through the
/// paired composition's route and a local session's through the local one; a kind without
/// a route (an owned child, or a route not composed) is an error naming this consumer,
/// never a silent no-op.
#[must_use]
pub fn answered_hook(
    answers: Arc<OnceLock<PairedAnswers>>,
    local_answers: Arc<OnceLock<LocalAnswers>>,
) -> AnsweredHook {
    Arc::new(move |principal, thread, ask, reply| {
        let unserved = || UnservedKind::new(ConversationConsumer::AnsweredHook, principal);
        match principal {
            PrincipalKey::Peer(peer) => {
                let route = answers.get().ok_or_else(unserved)?;
                route(peer, thread, ask, reply);
                Ok(())
            }
            PrincipalKey::Local(session) if session.is_session() => {
                let route = local_answers.get().ok_or_else(unserved)?;
                route(session, thread, ask, reply);
                Ok(())
            }
            PrincipalKey::Local(_) => Err(unserved()),
        }
    })
}

impl AttachServer {
    /// This session's conversation receiver and scheduler. The first call composes them
    /// with `compose`, which is not run again; a later call, from any front door and
    /// under any race, gets the existing ones. Every later turn is scoped with the
    /// receiver's request hook and the scheduler acts at the boundaries the hook cannot
    /// see; a turn's end nudges it itself. Nobody calls this unless local sessions or
    /// the operator's paired conversation is on, so otherwise the daemon has no
    /// receiver and the writer's held-message frames are refused.
    pub fn conversation_session(
        self: &Arc<Self>,
        compose: impl FnOnce() -> ConversationReceiver,
    ) -> (Arc<ConversationReceiver>, Arc<ConversationScheduler>) {
        let session = self.conversation_session.get_or_init(|| {
            let receiver = Arc::new(compose());
            let port = Arc::new(DaemonSessionTurns::new(Arc::downgrade(self)));
            let scheduler = Arc::new(ConversationScheduler::new(Arc::clone(&receiver), port));
            scheduler.watch_deadlines();
            let answers = Arc::new(OnceLock::new());
            let local_answers = Arc::new(OnceLock::new());
            let lease_server = Arc::downgrade(self);
            let nudge = Arc::clone(&scheduler);
            // The writer's held-message surface: a release re-decides the pairing of a
            // paired item, tells the asking side's own record `answered` for a released
            // reply, and nudges the scheduler.
            let surface = Arc::new(ConversationSurface::new(
                Arc::clone(&receiver),
                answered_hook(Arc::clone(&answers), Arc::clone(&local_answers)),
                Arc::new(move || {
                    let scheduler = Arc::clone(&nudge);
                    tokio::spawn(async move {
                        scheduler.run(Boundary::Idle).await;
                    });
                }),
                Arc::new(move |epoch| {
                    lease_server
                        .upgrade()
                        .is_some_and(|server| server.writer_lease_live(epoch))
                }),
            ));
            self.bind_held_surface(surface);
            ConversationSession {
                receiver,
                scheduler,
                paired: AtomicBool::new(false),
                answers,
                local_answers,
                attempts: parking_lot::Mutex::new(None),
                #[cfg(any(target_os = "linux", feature = "p2p"))]
                publisher: OnceLock::new(),
                replaced: OnceLock::new(),
                share_retired: OnceLock::new(),
                #[cfg(target_os = "linux")]
                local_link: OnceLock::new(),
                agent_sends: OnceLock::new(),
            }
        });
        (
            Arc::clone(&session.receiver),
            Arc::clone(&session.scheduler),
        )
    }

    /// The session's receiver and scheduler when a front door composed them; never
    /// composes one.
    pub fn conversation_receiver(
        &self,
    ) -> Option<(Arc<ConversationReceiver>, Arc<ConversationScheduler>)> {
        let session = self.conversation_session.get()?;
        Some((
            Arc::clone(&session.receiver),
            Arc::clone(&session.scheduler),
        ))
    }

    /// The session's one receipt publisher, started by the first caller. `None` on a
    /// daemon without a receiver.
    #[cfg(any(target_os = "linux", feature = "p2p"))]
    pub(in crate::adapters::daemon) fn receipt_publisher(&self) -> Option<Arc<ReceiptPublisher>> {
        let session = self.conversation_session.get()?;
        Some(Arc::clone(
            session
                .publisher
                .get_or_init(|| ReceiptPublisher::spawn(&session.receiver)),
        ))
    }

    /// The receipt publisher if a front door already started it.
    #[cfg(target_os = "linux")]
    pub(in crate::adapters::daemon) fn started_receipt_publisher(
        &self,
    ) -> Option<Arc<ReceiptPublisher>> {
        self.conversation_session.get()?.publisher.get().cloned()
    }

    /// Hand `notice` to the next attached writer, once for the daemon's life: a later call is
    /// ignored, and so is one after a writer has been told.
    pub fn queue_writer_notice(&self, notice: &str) {
        if !self
            .writer_notice_queued
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            *self.writer_notice.lock() = Some(notice.to_owned());
        }
    }

    /// Claim the session for the paired composition: `true` once. A second paired
    /// composition (the configured listener and a later lazy one) gets `false` and
    /// composes nothing.
    pub fn claim_paired_conversation(&self) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| !session.paired.swap(true, Ordering::SeqCst))
    }

    /// Route the answered record of a released paired reply to the sender's own record.
    pub fn bind_paired_answers(&self, answers: PairedAnswers) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.answers.set(answers).is_ok())
    }

    /// Route the answered record of a released local reply to the sender's own record.
    pub fn bind_local_answers(&self, answers: LocalAnswers) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.local_answers.set(answers).is_ok())
    }

    /// Whether a front door already built the session's attempt tracker, so that the sender
    /// record is open and must not be opened again.
    #[cfg(feature = "p2p")]
    pub fn has_attempt_tracker(&self) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.attempts.lock().is_some())
    }

    /// The session's one attempt tracker, on `wall_ms` (Unix milliseconds). Whichever front
    /// door asks first runs `open` (which opens the sender record) and sets the clock; the
    /// other joins the same tracker and `open` is not run. `None` on a daemon without a
    /// receiver. A failed `open` leaves nothing behind.
    pub fn shared_attempt_tracker<E>(
        &self,
        wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        open: impl FnOnce() -> Result<Arc<dyn AttemptStore>, E>,
    ) -> Option<Result<Arc<AttemptTracker>, E>> {
        let session = self.conversation_session.get()?;
        let mut slot = session.attempts.lock();
        if let Some(tracker) = slot.as_ref() {
            return Some(Ok(Arc::clone(tracker)));
        }
        Some(open().map(|store| {
            let receiver = Arc::clone(&session.receiver);
            let tracker = Arc::new(AttemptTracker::new(
                store,
                wall_ms,
                Arc::new(move |ask| {
                    receiver.with_mailbox(|mailbox| mailbox.clear_reply_wanted(ask));
                }),
                MAX_TRACKED_ATTEMPTS,
            ));
            *slot = Some(Arc::clone(&tracker));
            tracker
        }))
    }

    /// Keep the local sessions' sender for the life of the session: `true` once, and only
    /// on a daemon that has a receiver.
    #[cfg(target_os = "linux")]
    pub fn bind_local_link(
        &self,
        link: Arc<crate::adapters::local_sessions::link::LocalLink>,
    ) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.local_link.set(link).is_ok())
    }

    /// Keep the paired link's read of the model's sends: `true` once, and only on a daemon
    /// that has a receiver.
    pub fn bind_agent_sends(&self, reader: AgentSends) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.agent_sends.set(reader).is_ok())
    }

    /// The newest sends of this session's model to paired peers; `None` when no paired
    /// link is bound (so there is nothing to show).
    #[must_use]
    pub fn agent_sends(&self) -> Option<Vec<crate::adapters::rap::AgentSend>> {
        let reader = self.conversation_session.get()?.agent_sends.get()?;
        Some(reader())
    }

    /// The local sessions' sender; `None` unless the daemon opted in and composed it.
    #[cfg(target_os = "linux")]
    pub fn local_link(&self) -> Option<Arc<crate::adapters::local_sessions::link::LocalLink>> {
        self.conversation_session.get()?.local_link.get().cloned()
    }

    /// Bind the one listener told about each replaced session's successor: `true` once,
    /// and only on a daemon that has a receiver.
    pub fn bind_session_replaced(&self, listener: SessionReplaced) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.replaced.set(listener).is_ok())
    }

    /// Bind the one listener told that the session's guest links are over, at the first step
    /// of each replacement: `true` once, and only on a daemon that has a receiver.
    pub fn bind_share_retired(&self, listener: ShareRetired) -> bool {
        self.conversation_session
            .get()
            .is_some_and(|session| session.share_retired.set(listener).is_ok())
    }

    /// The first step of replacing the session, under the turn lock: stop its ingress and
    /// retire everything of this incarnation, guest links included. A daemon without a
    /// receiver does nothing.
    pub(super) fn close_conversation_session(&self) {
        if let Some(session) = self.conversation_session.get() {
            session.receiver.close_session();
            if let Some(retire) = session.share_retired.get() {
                retire();
            }
        }
    }

    /// The last step, under the turn lock and after the conversation changed, or failed
    /// to: open a fresh incarnation, then tell the listener, outside every receiver lock.
    pub(super) fn open_conversation_session(&self) {
        let Some(session) = self.conversation_session.get() else {
            return;
        };
        let incarnation = crate::adapters::daemon::conversation_receiver::fresh_incarnation();
        if let Err(error) = session.receiver.open_session(incarnation) {
            tracing::error!(%error, "the conversation session could not be opened after a replacement");
            return;
        }
        if let Some(listener) = session.replaced.get() {
            listener(incarnation);
        } else {
            // No local sessions to republish: the senders of the retired items are told
            // here, if anything can tell them.
            #[cfg(any(target_os = "linux", feature = "p2p"))]
            if let Some(publisher) = session.publisher.get().cloned() {
                tokio::spawn(async move { publisher.tell_retired().await });
            }
        }
    }
}

#[cfg(test)]
impl AttachServer {
    /// The daemon's own `/clear`, for the composition tests outside this module.
    pub(in crate::adapters::daemon) async fn clear_conversation_for_test(&self) {
        self.drive_user_turn_from("/clear".to_owned(), None, None)
            .await;
    }
}

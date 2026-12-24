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
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::conversation::scheduler::ConversationScheduler;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, MessageId, PrincipalKey, ThreadId, UnservedKind,
};
use crate::domain::services::conversation_mailbox::Boundary;

/// Tells a paired sender's own record that a released reply consumed its ask:
/// `(peer, thread, ask, reply)`.
pub type PairedAnswers = Arc<dyn Fn(&PeerId, &ThreadId, &MessageId, &MessageId) + Send + Sync>;

/// The daemon's receiving conversation: the receiver whose hook scopes every turn
/// and the scheduler that acts around them.
pub(super) struct ConversationSession {
    pub(super) receiver: Arc<ConversationReceiver>,
    pub(super) scheduler: Arc<ConversationScheduler>,
    /// Whether the paired composition (wire, link, tool, publisher) has claimed this
    /// session. It composes once; the receiver is shared.
    paired: AtomicBool,
    answers: Arc<OnceLock<PairedAnswers>>,
}

/// The answered hook of the writer's surface. A paired peer's record is told through the
/// paired composition's route; a kind without a route is an error naming this consumer,
/// never a silent no-op.
#[must_use]
pub fn answered_hook(answers: Arc<OnceLock<PairedAnswers>>) -> AnsweredHook {
    Arc::new(move |principal, thread, ask, reply| match principal {
        PrincipalKey::Peer(peer) => match answers.get() {
            Some(route) => {
                route(peer, thread, ask, reply);
                Ok(())
            }
            None => Err(UnservedKind::new(
                ConversationConsumer::AnsweredHook,
                principal,
            )),
        },
        PrincipalKey::Local(_) => Err(UnservedKind::new(
            ConversationConsumer::AnsweredHook,
            principal,
        )),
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
            let answers = Arc::new(OnceLock::new());
            let lease_server = Arc::downgrade(self);
            let nudge = Arc::clone(&scheduler);
            // The writer's held-message surface: a release re-decides the pairing of a
            // paired item, tells the asking side's own record `answered` for a released
            // reply, and nudges the scheduler.
            let surface = Arc::new(ConversationSurface::new(
                Arc::clone(&receiver),
                answered_hook(Arc::clone(&answers)),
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
            }
        });
        (
            Arc::clone(&session.receiver),
            Arc::clone(&session.scheduler),
        )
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
}

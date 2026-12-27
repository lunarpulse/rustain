//! Where the daemon hands its own dialogs to guest links (Story 26.4, slice S4a).
//!
//! The approval gate sees every tool approval the moment it is raised and the moment it is
//! decided or cancelled, and the turn's event pump sees every question a turn asks. Both tell
//! the one [`GuestDialogs`] a composition bound, if any. Without one, nothing is offered to
//! anybody and a question is dropped exactly as it was before: the daemon has no card for it.
//! The trait carries no authority: what may be offered, to whom and what an answer does is the
//! binder's to judge.

use std::sync::Arc;

use async_trait::async_trait;

use super::AttachServer;
use crate::domain::events::QuestionChoice;
use crate::domain::models::RequestId;
use crate::domain::services::approval_runtime::ApprovalRuntime;

/// A question a turn asked, with the finite answers it offers. Answering `answer` ends the
/// question; dropping it ends the turn as it always did.
pub struct GuestQuestion {
    pub tool_use_id: String,
    pub question: String,
    pub choices: Vec<QuestionChoice>,
    pub answer: tokio::sync::oneshot::Sender<String>,
}

#[async_trait]
pub trait GuestDialogs: Send + Sync {
    /// A tool approval (or sender consent) was raised on `runtime`.
    async fn requested(&self, runtime: &Arc<ApprovalRuntime>, id: &RequestId);
    /// A tool approval was decided or cancelled, by anyone.
    async fn closed(&self, id: &RequestId);
    /// A turn asked a question.
    async fn question(&self, question: GuestQuestion);
}

/// What the room fallback learns of the approval lifecycle (Story 28.5). Independent of
/// [`GuestDialogs`]: it works with sharing off, hears no question and carries no authority of
/// its own. The listener receives ids and nothing of a call; it reads what it needs from the
/// runtime it is handed.
#[async_trait]
pub trait RoomApprovalObserver: Send + Sync {
    /// A tool approval or sender consent was raised on `runtime`.
    async fn requested(&self, runtime: &Arc<ApprovalRuntime>, id: &RequestId);
    /// A tool approval was decided or cancelled, by anyone.
    async fn closed(&self, id: &RequestId);
    /// Events may have been lost, or a gate was re-armed: compare what is published with what
    /// `runtime` holds now.
    async fn reconcile(&self, runtime: &Arc<ApprovalRuntime>);
    /// Whether the approvals of `conversation` stay home: no control link may decide them.
    fn routes_home(&self, conversation: &str) -> bool;
    /// Hold the room authority gate while a local commit that may change authority is made, so
    /// a final answer from another host is judged before it or after it, never in between.
    async fn commit_gate(&self) -> Box<dyn Send>;
}

impl AttachServer {
    /// Bind the room fallback's observer (once). Unbound, no wait is published.
    pub fn bind_room_observer(&self, observer: Arc<dyn RoomApprovalObserver>) -> bool {
        self.approval_gate.room_observer.set(observer).is_ok()
    }

    /// The room fallback's observer, if one is bound.
    pub(in crate::adapters::daemon) fn room_observer(
        &self,
    ) -> Option<Arc<dyn RoomApprovalObserver>> {
        self.approval_gate.room_observer.get().cloned()
    }

    /// Bind the daemon's guest dialogs (once). Unbound, nothing is offered.
    pub fn bind_guest_dialogs(&self, dialogs: Arc<dyn GuestDialogs>) -> bool {
        self.approval_gate.guest.set(dialogs).is_ok()
    }

    /// A turn's question: offered to a guest if a binding takes it, dropped otherwise.
    pub(super) async fn guest_question(&self, question: GuestQuestion) {
        if let Some(dialogs) = self.approval_gate.guest.get() {
            dialogs.question(question).await;
        }
    }
}

#[cfg(test)]
#[path = "guest_dialogs_tests.rs"]
mod tests;

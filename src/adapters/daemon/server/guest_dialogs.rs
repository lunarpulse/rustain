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

impl AttachServer {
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

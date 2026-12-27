//! Story 26.4 S3 — the stop a share link with control asks for, and the report of the running
//! turn that lets a guest name one. The guest was authorized by the issuer (a live link of the
//! control role); what is left here is the turn: the stop is bound to one turn generation, so a
//! confirmation that arrives after that turn ended spares whatever runs next, and it fires the
//! turn's cancellation and nothing else — it stages no text and starts no turn.

use super::*;

impl ConnRegistry {
    /// Fire the cancellation of the running turn `generation`, in one synchronous step under
    /// the registry fence. Anything else — no turn, another generation, a turn whose token
    /// is not exposed, one already stopping — fires nothing.
    pub(super) fn interrupt_for_guest(&mut self, generation: TurnGeneration) -> InterruptOutcome {
        self.active_turn.interrupt(generation)
    }
}

impl AttachServer {
    /// Stop turn `generation` for a guest the issuer has authorized.
    pub(in crate::adapters::daemon) async fn interrupt_for_guest(
        &self,
        generation: TurnGeneration,
    ) -> InterruptOutcome {
        self.registry.lock().await.interrupt_for_guest(generation)
    }

    /// Tell the writers a link of `host` stopped the agent's running turn.
    pub(in crate::adapters::daemon) async fn notify_guest_stop(&self, host: &str) {
        self.notify_local_completion(
            crate::domain::models::NoticeLevel::Advisory,
            format!("{host}'s link stopped the agent's turn."),
        )
        .await;
    }

    /// Tell the writers what a link did to a dialog of the agent, or that one waits on a host.
    pub(in crate::adapters::daemon) async fn notify_guest_dialog(&self, text: String) {
        self.notify_local_completion(crate::domain::models::NoticeLevel::Advisory, text)
            .await;
    }

    /// Begin a turn as the turn driver does, for a test that holds it open.
    #[cfg(test)]
    pub(in crate::adapters::daemon) async fn begin_turn_for_test(
        &self,
        cancel: &CancellationToken,
    ) -> TurnGeneration {
        let generation = self.registry.lock().await.begin_turn(Some(cancel));
        self.share_turn(Some(generation.0)).await;
        generation
    }

    /// End that turn as the turn driver does.
    #[cfg(test)]
    pub(in crate::adapters::daemon) async fn end_turn_for_test(&self, generation: TurnGeneration) {
        self.registry.lock().await.end_turn(generation);
        self.share_turn(None).await;
    }
}

#[cfg(test)]
mod tests;

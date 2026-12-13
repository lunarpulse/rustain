//! Story 22.5 — the attached effort capability.
//!
//! The effort is the daemon conversation's own (`Conversation.effort`, saved with it). A
//! trusted-local attachment may read it; only the registered trusted-local read-write
//! writer may change it, and the change is acknowledged to that connection alone. It
//! applies to the next interactive terminal turn (see `DaemonTurnRuntime::spawn_turn`),
//! never to a turn already running and never to a channel, cron or peer turn.
//!
//! Nothing here builds the turn runtime: a view carries the model-dependent facts only
//! once the daemon already has one, so a read-only mirror can never start provider or MCP
//! work by asking.
use super::*;
use crate::adapters::daemon::protocol::{EffortOutcome, EffortRefusal, EffortView};
use crate::domain::models::reasoning::Reasoning;

impl AttachServer {
    /// The conversation's effort as an attached client sees it.
    async fn effort_view(&self, own: Option<Reasoning>) -> EffortView {
        let config = self.core.config.load_full();
        let requested = own.unwrap_or(config.operator_effort.effort);
        let mut view = EffortView {
            requested,
            own: own.is_some(),
            effective: None,
            note: None,
            levels: Vec::new(),
            known: false,
        };
        if let Some(runtime) = self.core.built_runtime() {
            let (resolved, options) = runtime.effort_facts(requested);
            view.effective = Some(resolved.effective);
            view.note = resolved.notice().map(|notice| notice.text());
            view.levels = options.levels;
            view.known = options.known;
        }
        view
    }

    /// Reader-side answer to one [`ClientFrame::InspectEffort`]: outside the operator
    /// FIFO, to the asking connection's own queue.
    pub(super) async fn answer_inspect_effort(
        &self,
        tier: ConnectionTier,
        reply: &mpsc::Sender<DaemonFrame>,
        request: u32,
    ) {
        let outcome = if tier == ConnectionTier::Peer {
            EffortOutcome::Refused {
                reason: EffortRefusal::PeerTier,
            }
        } else {
            let own = self.conversation.lock().await.effort;
            EffortOutcome::Current {
                view: self.effort_view(own).await,
            }
        };
        let _ = reply.try_send(DaemonFrame::EffortResult { request, outcome });
    }

    /// One [`ClientFrame::SetEffort`], run by the writer's operator FIFO worker. The
    /// worker already drops work from a connection that is no longer the latest writer;
    /// the registry is asked again here, in the same step that reads the writer.
    pub(super) async fn apply_set_effort(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        request: u32,
        effort: Reasoning,
    ) {
        let refusal = if tier == ConnectionTier::Peer {
            Some(EffortRefusal::PeerTier)
        } else if mode != AttachMode::ReadWrite {
            Some(EffortRefusal::ReadOnly)
        } else if self.last_writer_conn_id.load(Ordering::SeqCst) != conn_id
            || self
                .registry
                .lock()
                .await
                .approval_writer()
                .map(|conn| conn.id)
                != Some(conn_id)
        {
            Some(EffortRefusal::NotWriter)
        } else {
            None
        };
        let outcome = match refusal {
            Some(reason) => EffortOutcome::Refused { reason },
            None => {
                let snapshot = {
                    let mut conversation = self.conversation.lock().await;
                    conversation.effort = Some(effort);
                    conversation.updated_at = crate::domain::models::session_meta::now_unix();
                    conversation.clone()
                };
                let view = self.effort_view(Some(effort)).await;
                match self.core.storage.save_conversation(&snapshot).await {
                    Ok(_) => EffortOutcome::Applied { view },
                    Err(error) => {
                        tracing::warn!(%error, "daemon: persisting the conversation effort failed");
                        EffortOutcome::AppliedUnsaved { view }
                    }
                }
            }
        };
        self.send_to(conn_id, DaemonFrame::EffortResult { request, outcome })
            .await;
    }
}

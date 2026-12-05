//! Commit scheduler completions to the daemon conversation and tell the
//! attached operator that background work settled.
use super::*;

/// Status-only operator notice for a scheduled completion. It names the job and
/// how it ended; never the prompt, the reply or any tool output. Anything but a
/// clean completion is `Advisory`, so it cannot read as success and does not end
/// an attached client's active turn.
#[cfg(feature = "cron")]
fn cron_notice(completion: &CronCompletion) -> (crate::domain::models::NoticeLevel, String) {
    use crate::adapters::scheduler::cron::CronOutcome;
    use crate::domain::models::NoticeLevel;
    let level = match completion.outcome {
        CronOutcome::Completed => NoticeLevel::Info,
        CronOutcome::Failed
        | CronOutcome::TimedOut
        | CronOutcome::Skipped
        | CronOutcome::Incomplete => NoticeLevel::Advisory,
    };
    (level, completion.outcome.summary(&completion.job_name))
}

impl AttachServer {
    #[cfg(feature = "cron")]
    pub(super) async fn commit_cron_completion(&self, completion: CronCompletion) {
        let text = format!("[cron: {}] {}", completion.job_name, completion.result_text);
        let mut conv = self.conversation.lock().await;
        conv.messages.push(ChatMessage {
            id: generate_message_id(),
            role: MessageRole::Assistant,
            content: text,
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: crate::domain::models::session_meta::now_unix(),
            token_count: None,
            stop_reason: Some(StopReason::EndTurn),
            synthetic: false,
            images: vec![],
            origin: ChannelKind::Cron,
            authorship: crate::domain::models::Authorship::HumanWritten,
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        });
        let now = crate::domain::models::session_meta::now_unix();
        conv.updated_at = now;
        conv.last_response_at = Some(now);
        if let Err(e) = self.core.storage.save_conversation(&conv).await {
            tracing::warn!(error = %e, "daemon: persisting cron completion failed");
        }
        drop(conv);
        let (level, message) = cron_notice(&completion);
        self.notify_local_completion(level, message).await;
    }

    #[cfg(not(feature = "cron"))]
    pub(super) async fn commit_cron_completion(&self, _completion: CronCompletion) {}

    /// Send one status-only completion notice to TrustedLocal attachments (the
    /// attached TUI) as the existing `SystemNotice` event. Peer attachments are
    /// filtered out before any per-connection queue is touched. `message` must
    /// carry no prompt, reply or tool output. Never blocks: a full or closed
    /// queue drops that attachment, as every other fanout does.
    pub(super) async fn notify_local_completion(
        &self,
        level: crate::domain::models::NoticeLevel,
        message: String,
    ) {
        let frame = DaemonFrame::Event(RawEvent {
            conversation_id: None,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            kind: RawEventKind::SystemNotice { level, message },
        });
        let dead = self.registry.lock().await.fanout_peer_row(&frame);
        if dead.is_empty() {
            return;
        }
        {
            let mut reg = self.registry.lock().await;
            for id in &dead {
                tracing::info!(conn = id, "daemon: dropping slow/closed attach connection");
                reg.remove(*id);
            }
        }
        // The registry lock is released before the retract slots are touched.
        #[cfg(feature = "a2a")]
        {
            let mut retracts = self.team_retracts.lock().await;
            for id in &dead {
                retracts.remove(id);
            }
        }
    }
}

impl AttachServer {
    /// Send one status-only completion summary to the daemon's already-composed
    /// channel destination (`ChannelPort::notify_completion(summary, None)`).
    /// No default destination exists: with no channel installed, or an adapter
    /// without an unattended route, nothing is sent. One bounded attempt, no
    /// retry, abandoned at daemon shutdown; a failure is logged without the
    /// adapter's error text. `summary` must carry no prompt, reply or tool output.
    pub(super) async fn notify_configured_completion(&self, summary: &str) {
        const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        let Some(channel) = self.completion_channel.get() else {
            return;
        };
        tokio::select! {
            biased;
            _ = self.completion_shutdown.cancelled() => {}
            sent = tokio::time::timeout(SEND_TIMEOUT, channel.notify_completion(summary, None)) => {
                match sent {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => tracing::warn!("daemon: completion notice to channel failed"),
                    Err(_) => tracing::warn!("daemon: completion notice to channel timed out"),
                }
            }
        }
    }
}

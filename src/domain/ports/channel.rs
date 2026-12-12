#![allow(dead_code)]
//! SDK STABILITY: New methods MUST carry a default impl. Removing a method
//! or changing a signature is a MAJOR version bump. See
//! docs/adapter-composition.md § Adapter SDK Compatibility (Story 8.3 AC-6).
/// Routes one admitted inbound channel message to the approval authority
/// before it can become a turn (Story 24.2). Adapters hold it optionally; with
/// none set, every message takes the ordinary path exactly as before.
#[async_trait::async_trait]
pub trait ChannelReplyRouter: Send + Sync {
    /// `text` MUST be the original message exactly as the channel delivered it,
    /// before any model-input sanitization (which strips markers, truncates and
    /// normalizes). `sender` is the admitted chat identity (allow-listed by the
    /// adapter); `authentic` says whether the adapter could establish that this
    /// message was originally authored by that identity (it is `false` for
    /// forwarded, via-bot, non-private or bot-authored messages). `authentic` is
    /// the ONLY thing that lets a message act; an unauthentic message is still
    /// attributed to `sender` so exposed codes can be redacted and retired.
    ///
    /// `Some(reply)`: the message used the reserved decision syntax or carried an
    /// approval code token and is consumed: send `reply` back and do NOT forward
    /// it as a turn. `None`: not an approval message; handle it normally.
    async fn route(
        &self,
        from: crate::domain::models::ChannelKind,
        sender: &str,
        authentic: bool,
        text: &str,
    ) -> Option<String>;
}

/// Multi-channel communication (TUI, Telegram, Slack, etc.).
///
/// Claudian equivalent: N/A (v1.0+ port, no Claudian counterpart)
// 2026-05-17 — Story 8.4 added shutdown_loop/start_loop (cold tier)
// following the additive-with-defaults discipline. No existing adapters needed changes.
// 2026-05-19 — Story 8.5 added health_snapshot() with default HealthSummary::unknown() impl
// following additive-with-defaults discipline. No existing adapters needed changes.
// Real metrics ship with real adapters in Epic 12.
#[async_trait::async_trait]
pub trait ChannelPort: Send + Sync {
    // v1.0: channel methods
    fn health_snapshot(&self) -> crate::domain::models::HealthSummary {
        crate::domain::models::HealthSummary::unknown()
    }
    /// Live link-state updates for an adapter that publishes them (Story C-12 AC4).
    /// `None` (the default) means the adapter only answers `health_snapshot`;
    /// the daemon publishes nothing for it. The receiver's current value is the
    /// late-attach snapshot; each change is one live update.
    fn health_updates(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<crate::domain::models::ChannelLinkState>> {
        None
    }
    async fn shutdown_loop(&self) -> Result<(), crate::domain::errors::TransitionError> {
        Ok(())
    }
    async fn start_loop(&self) -> Result<(), crate::domain::errors::TransitionError> {
        Ok(())
    }
    /// Push an unsolicited message to the channel's configured destination (for
    /// example a cron result forward). Default is no-op for terminal/noop
    /// channels. Story 12.4 AC3.
    async fn notify(&self, _text: &str) -> Result<(), crate::domain::errors::TransitionError> {
        Ok(())
    }
    /// Send `text` to one specific allow-listed recipient (a Slack user ID or a
    /// Telegram chat ID, as the adapter's allow-list spells it) and nowhere
    /// else. The default is an error, never a silent success: an adapter that
    /// cannot address a recipient must not appear to have delivered.
    async fn notify_recipient(
        &self,
        _recipient: &str,
        _text: &str,
    ) -> Result<(), crate::domain::errors::TransitionError> {
        Err(crate::domain::errors::TransitionError::RestartFailed {
            port_type: "channels",
            adapter_id: "unsupported".into(),
            reason: "this channel cannot address a single recipient".into(),
        })
    }
    /// Install the approval reply router (Story 24.2). Default: ignored.
    fn set_reply_router(&self, _router: std::sync::Arc<dyn ChannelReplyRouter>) {}
    /// Push a completion notice. `summary` is status-only text (no prompt, reply
    /// or tool output); `scheduled_reply` is a result the owner explicitly chose
    /// to forward. The default sends the reply when present, else the summary,
    /// exactly as `notify` always did; an adapter whose destination must never
    /// receive model output overrides this to send only `summary`.
    async fn notify_completion(
        &self,
        summary: &str,
        scheduled_reply: Option<&str>,
    ) -> Result<(), crate::domain::errors::TransitionError> {
        self.notify(scheduled_reply.unwrap_or(summary)).await
    }
}

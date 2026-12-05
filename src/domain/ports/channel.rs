#![allow(dead_code)]
//! SDK STABILITY: New methods MUST carry a default impl. Removing a method
//! or changing a signature is a MAJOR version bump. See
//! docs/adapter-composition.md § Adapter SDK Compatibility (Story 8.3 AC-6).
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

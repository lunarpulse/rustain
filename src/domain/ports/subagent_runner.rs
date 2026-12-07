use crate::domain::models::{AgentId, AgentLaunchSpec, SubagentError, TaskHandle};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

/// The one end-to-end allowance for capturing an isolated child's change: the
/// runner bounds the capture by it and a collector waits at least as long, so a
/// capture that finished within its allowance is never dropped at the handoff.
pub const CAPTURE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

tokio::task_local! {
    /// The immediate parent a root launch is counted under by the runner's
    /// fan-out admission: the launching session (direct task) or the wave's
    /// owning coordinator. Scoped by the caller around `launch`; absent, a root
    /// launch counts against the session root.
    pub static LAUNCH_PARENT: String;
}

/// Contract for launching a subagent. Implemented by `InProcessSubagentRunner`
/// (Story 10.0, this story) and `BackgroundSubagentRunner` (deferred Story 10.9).
/// Per ADR-10-1: swapping FG↔BG is a composition-root binding decision, not an
/// architectural change. Per ADR-06-09: shared ports (`ProviderPort`,
/// `StoragePort`, `SecurityPort`, `ApprovalRuntime`, `ToolScheduler`, `EventBus`)
/// are passed in via Arc<dyn Trait> at construction time, not on `launch()`.
#[async_trait]
pub trait SubagentRunner: Send + Sync {
    async fn launch(
        &self,
        spec: AgentLaunchSpec,
        cancel: CancellationToken,
        parent: Option<&TaskHandle>,
        agent_id: AgentId,
    ) -> Result<TaskHandle, SubagentError>;

    /// Story 23.7: the caller of a child whose workspace must outlive its
    /// capture (a Git worktree) confirms the captured change is durably stored
    /// for review, or explicitly discarded. Only then may the runner release the
    /// checkout; without it the checkout is retained for recovery. A runner with
    /// no such workspace ignores it.
    async fn release_capture(&self, _agent_id: &AgentId) {}

    /// Story 23.7: the wave owned by `coordinator` is complete; a runner whose
    /// workspaces pin a baseline per wave releases it once no child is live.
    async fn close_scope(&self, _coordinator: &AgentId) {}
}

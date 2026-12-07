use crate::domain::models::{AgentId, AgentLaunchSpec, SubagentError, TaskHandle};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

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
}

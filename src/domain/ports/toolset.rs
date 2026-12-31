#![allow(dead_code)]
//! SDK STABILITY: New methods MUST carry a default impl. Removing a method
//! or changing a signature is a MAJOR version bump. See
//! docs/adapter-composition.md § Adapter SDK Compatibility (Story 8.3 AC-6).
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::errors::ToolError;
use crate::domain::events::ToolProgressEvent;
use crate::domain::models::checkpoint::CheckpointId;
use crate::domain::models::{ToolDefinition, ToolResult};

/// Tool discovery and execution.
///
/// Claudian equivalent: `src/core/tools/toolManager.ts`
// 2026-05-19 — Story 8.5 added health_snapshot() with default HealthSummary::unknown() impl
// following additive-with-defaults discipline. No existing adapters needed changes.
// Real metrics ship with real adapters in Epic 12.
//
// 2026-05-20 — Story 9.1 added swap_tier() with default SwapTier::Hot +
// prepare_detach/receive_state/post_transition_verify defaults returning Ok(empty),
// matching the warm-tier protocol from Story 8.4. Composite override returns Warm.
//
// 2026-05-21 — Story 9.3b added `describe() -> Vec<ToolDescriptor>` sibling to
// `available_tools()`. Default returns `Vec::new()` so existing implementors
// compile unchanged.
/// The tool-call error text of a command whose process group could not be proved empty.
pub const CONTAINMENT_UNPROVED: &str = "containment-unproved";

/// Host-constructed ceilings of a delegated command (Story 24.5). They travel as an argument
/// of [`ToolSetPort::execute_confined_command`], never inside a tool call's JSON, so a model
/// cannot supply them.
#[derive(Clone, Debug, Default)]
pub struct CommandCeilings {
    /// Exactly these variables; nothing of the host's environment.
    pub env: Vec<(String, String)>,
    /// The most output bytes retained (and the most any single read holds).
    pub output_cap: usize,
    /// Fixture-only: report the command's group as still present after the stop.
    #[cfg(feature = "test-acp-fixture")]
    pub inject_group_present: bool,
}

#[async_trait]
pub trait ToolSetPort: Send + Sync {
    fn available_tools(&self) -> Vec<ToolDefinition>;

    /// Domain catalog shape — companion to `available_tools()`.
    ///
    /// `available_tools() -> Vec<ToolDefinition>` is the LLM-wire shape
    /// (serialized into Anthropic / OpenAI / Ollama tool schemas); it stays as-is.
    /// `describe() -> Vec<ToolDescriptor>` is the domain catalog shape consumed
    /// by `FilteredCatalog` (Story 9.4 Phase A), `IndexableItem` (Story 9.7
    /// Phase B), and `SkillExposurePort` (Story 9.6 Phase A).
    ///
    /// Default returns `Vec::new()` so existing implementors (`NoOpToolSet`,
    /// `MockToolSet`) compile unchanged per Story 8.3 AC-6 additive discipline.
    /// Concrete adapters that hold a `CapabilityRegistry` should override —
    /// `CompositeToolsetAdapter` overrides to return
    /// `self.capability_registry.snapshot().iter().map(ToolDescriptor::from).collect()`.
    fn describe(&self) -> Vec<crate::domain::models::tool_descriptor::ToolDescriptor> {
        Vec::new()
    }

    fn health_snapshot(&self) -> crate::domain::models::HealthSummary {
        crate::domain::models::HealthSummary::unknown()
    }

    /// Workspace root this adapter resolves relative tool paths against.
    ///
    /// Story 19.1 code review: the Write display diff must derive its snapshot
    /// key from the SAME absolute path `execute_write` snapshotted. Returning
    /// `None` means "this adapter does not resolve paths", and callers must
    /// then decline to guess rather than fall back to the process CWD — the
    /// coincidence that used to make the key agree.
    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Returns the swap tier for this tools adapter.
    /// `ToolSetAdapter` (builtin) inherits the default `Hot`.
    /// `CompositeToolsetAdapter` overrides to `Warm` (Story 9.1).
    fn swap_tier(&self) -> crate::domain::services::swap_tier::SwapTier {
        crate::domain::services::swap_tier::SwapTier::Hot
    }

    /// Warm-tier protocol: capture state before profile switch.
    /// Default returns empty — stateless adapters need no preparation.
    async fn prepare_detach(
        &self,
    ) -> Result<crate::domain::models::TransitionState, crate::domain::errors::TransitionError>
    {
        Ok(crate::domain::models::TransitionState::empty("tools"))
    }

    /// Warm-tier protocol: restore state after profile switch.
    /// Default is a no-op.
    async fn receive_state(
        &self,
        _state: crate::domain::models::TransitionState,
    ) -> Result<(), crate::domain::errors::TransitionError> {
        Ok(())
    }

    /// Warm-tier protocol: verify integrity after transition.
    /// Default returns Ok.
    async fn post_transition_verify(&self) -> Result<(), crate::domain::errors::TransitionError> {
        Ok(())
    }

    /// After a turn was aborted: finish every command process group this tool set started
    /// and has not seen end (kill the whole group, wait until it is gone). Returns how many
    /// groups could not be proved gone; the caller treats any as unproved cleanup. The
    /// default has no commands.
    async fn settle_commands(&self) -> usize {
        0
    }

    /// Support downcasting from `dyn ToolSetPort` to concrete types.
    /// Used by infrastructure code that needs adapter-specific methods
    /// (e.g., status panel MCP sub-rows, startup MCP connect).
    ///
    /// # Default behaviour
    ///
    /// Returns a private sentinel type.  Concrete adapters that wish to be
    /// downcastable (e.g. `CompositeToolsetAdapter`) MUST override this.
    /// Callers should always use `downcast_ref()` and handle `None` — never
    /// call `as_any()` directly without a fallback.
    fn as_any(&self) -> &dyn std::any::Any {
        struct Sentinel;
        static SENTINEL: Sentinel = Sentinel;
        &SENTINEL
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError>;

    /// Execute a tool with per-call identity and optional progress channel.
    ///
    /// Default impl delegates to `execute()` so existing implementors
    /// (MockToolSet, NoOp) compile unchanged. Story 16.9.
    async fn execute_with_id(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
    ) -> Result<ToolResult, ToolError> {
        let _ = (tool_use_id, progress_tx);
        self.execute(tool_name, input, cancel).await
    }

    /// Execute with route-aware per-call identity. Existing adapters retain
    /// their established behavior through the `execute_with_id` default.
    async fn execute_invocation(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
        _invocation: &crate::domain::models::ToolInvocation<'_>,
    ) -> Result<ToolResult, ToolError> {
        self.execute_with_id(tool_name, tool_use_id, input, cancel, progress_tx)
            .await
    }

    /// Run `Bash` under host-set ceilings. A tool set that cannot confine a command refuses.
    async fn execute_confined_command(
        &self,
        _tool_use_id: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
        _progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
        _ceilings: &CommandCeilings,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::ExecutionFailed(
            "this tool set cannot confine a delegated command".into(),
        ))
    }

    /// Publish one executed call's outcome: the scheduler hands every result through here
    /// before any observer, event or model sees it (Epic 23 R5). A tools adapter that keeps
    /// oversized output in a trusted store returns the bounded excerpt and issued reference
    /// in place of the body, or an error when it could not store it. Default: unchanged.
    async fn publish_result(
        &self,
        _request: &crate::domain::models::ToolCallRequest,
        _invocation: &crate::domain::models::ToolInvocation<'_>,
        _provenance: crate::domain::models::ProvenanceTag,
        _cancel: &CancellationToken,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        result
    }

    /// Validate tool input against its declared schema.
    /// Default implementation accepts everything; strict validation is deferred
    /// to MCP integration (Story 9-2) where schemas matter.
    fn validate_input(
        &self,
        _tool_name: &str,
        _input: &serde_json::Value,
    ) -> Result<(), ToolError> {
        Ok(())
    }

    /// Query whether a tool is safe to execute in parallel with others.
    /// Unknown tools default to `false` (sequential fallback).
    fn is_parallel_safe(&self, tool_name: &str) -> bool {
        self.available_tools()
            .iter()
            .find(|t| t.name == tool_name)
            .map(|t| t.parallel_safe)
            .unwrap_or(false)
    }

    /// Story 26.11: whether the result of `tool_name` belongs to the operator alone, as a team
    /// proposal's does: observers of the session are not sent its text.
    fn results_are_operator_private(&self, _tool_name: &str) -> bool {
        false
    }

    /// Story 26.11: a reason this call may not start at all, known from its route alone. Asked
    /// before the permission chain raises any approval, so a launch no one may make is never
    /// offered to the operator. `None` for every tool of a host without a launch gate.
    fn refusal_before_approval(
        &self,
        _tool_name: &str,
        _route: Option<crate::domain::models::turn::TurnRoute>,
    ) -> Option<String> {
        None
    }

    async fn set_execution_context(
        &self,
        _conversation_id: String,
        _checkpoint: CheckpointId,
        _activation_depth: u8,
    ) {
    }
}

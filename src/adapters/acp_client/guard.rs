//! The spoke's tool set with the child's own live grant re-read at execution (Story 24.5).
//!
//! The broker validates the grant before it enters the scheduler, but a request may then wait
//! a long time for the operator. The scheduler calls the tool set only after the decision, so
//! this wrapper re-reads the child's authority immediately before the read, write or command
//! actually runs: an approval given before a revocation changes nothing.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::errors::ToolError;
use crate::domain::events::ToolProgressEvent;
use crate::domain::models::{
    AgentId, CapabilityFlag, CapabilityToken, ToolDefinition, ToolInvocation, ToolResult,
};
use crate::domain::ports::{AuthorityProvider, ToolSetPort};

/// The ceilings of an attempt's terminals, held by the host on both sides of the broker/tool
/// boundary: the profile's own variables are fixed, and each terminal's output bound is
/// registered by the broker under the terminal's call id. Nothing here is parsed from a tool
/// call.
fn is_bash(tool_name: &str) -> bool {
    tool_name == "Bash" || tool_name == "bash"
}

pub struct TerminalCeilings {
    env: Vec<(String, String)>,
    caps: parking_lot::Mutex<std::collections::HashMap<String, usize>>,
    #[cfg(feature = "test-acp-fixture")]
    inject_group_present: bool,
}

impl TerminalCeilings {
    pub fn new(env: Vec<(String, String)>) -> Self {
        Self {
            env,
            caps: parking_lot::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "test-acp-fixture")]
            inject_group_present: false,
        }
    }

    /// Fixture-only: terminals report their group as still present after the stop.
    #[cfg(feature = "test-acp-fixture")]
    #[must_use]
    pub fn with_group_present_injection(mut self, on: bool) -> Self {
        self.inject_group_present = on;
        self
    }

    /// The output bound of the terminal run under `call_id`.
    pub fn register(&self, call_id: &str, output_cap: usize) {
        self.caps.lock().insert(call_id.to_owned(), output_cap);
    }

    /// Drop the entry of a call that will never execute (denied, refused, ended).
    pub fn forget(&self, call_id: &str) {
        self.caps.lock().remove(call_id);
    }

    /// The attempt is over: no waiting call will ever execute.
    pub fn clear(&self) {
        self.caps.lock().clear();
    }

    /// Entries still waiting for a call to execute (a test and cleanup seam).
    #[doc(hidden)]
    pub fn pending(&self) -> usize {
        self.caps.lock().len()
    }

    fn take(&self, call_id: &str) -> crate::domain::ports::CommandCeilings {
        let cap = self.caps.lock().remove(call_id);
        crate::domain::ports::CommandCeilings {
            env: self.env.clone(),
            // A command nobody registered is bounded by the smallest default.
            output_cap: cap.unwrap_or(super::broker::DEFAULT_TERMINAL_OUTPUT + 4),
            #[cfg(feature = "test-acp-fixture")]
            inject_group_present: self.inject_group_present,
        }
    }
}

pub struct GuardedTools {
    inner: Arc<dyn ToolSetPort>,
    ceilings: Arc<TerminalCeilings>,
    authority: Arc<dyn AuthorityProvider>,
    token: CapabilityToken,
    agent_id: AgentId,
}

impl GuardedTools {
    pub fn new(
        inner: Arc<dyn ToolSetPort>,
        authority: Arc<dyn AuthorityProvider>,
        token: CapabilityToken,
        agent_id: AgentId,
        ceilings: Arc<TerminalCeilings>,
    ) -> Self {
        Self {
            inner,
            ceilings,
            authority,
            token,
            agent_id,
        }
    }

    /// A command always runs under the attempt's ceilings, whatever the call's JSON says.
    async fn confined(
        &self,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
    ) -> Result<ToolResult, ToolError> {
        let ceilings = self.ceilings.take(tool_use_id);
        self.inner
            .execute_confined_command(tool_use_id, input, cancel, progress_tx, &ceilings)
            .await
    }

    async fn admit(&self, tool_name: &str, cancel: &CancellationToken) -> Result<(), ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let flag = if tool_name == "Read" {
            CapabilityFlag::ReadFs
        } else {
            CapabilityFlag::WriteFs
        };
        self.authority
            .validate(&self.token, &flag, &self.agent_id)
            .await
            .map_err(|_| {
                ToolError::ExecutionFailed("the delegated grant is no longer valid".into())
            })
    }
}

#[async_trait]
impl ToolSetPort for GuardedTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        self.inner.available_tools()
    }

    fn describe(&self) -> Vec<crate::domain::models::tool_descriptor::ToolDescriptor> {
        self.inner.describe()
    }

    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.inner.workspace_root()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self.inner.as_any()
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        self.admit(tool_name, &cancel).await?;
        if is_bash(tool_name) {
            return self.confined("", input, cancel, None).await;
        }
        self.inner.execute(tool_name, input, cancel).await
    }

    async fn execute_with_id(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
    ) -> Result<ToolResult, ToolError> {
        self.admit(tool_name, &cancel).await?;
        if is_bash(tool_name) {
            return self.confined(tool_use_id, input, cancel, progress_tx).await;
        }
        self.inner
            .execute_with_id(tool_name, tool_use_id, input, cancel, progress_tx)
            .await
    }

    async fn execute_invocation(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
        invocation: &ToolInvocation<'_>,
    ) -> Result<ToolResult, ToolError> {
        self.admit(tool_name, &cancel).await?;
        if is_bash(tool_name) {
            return self.confined(tool_use_id, input, cancel, progress_tx).await;
        }
        self.inner
            .execute_invocation(
                tool_name,
                tool_use_id,
                input,
                cancel,
                progress_tx,
                invocation,
            )
            .await
    }

    async fn publish_result(
        &self,
        request: &crate::domain::models::ToolCallRequest,
        invocation: &ToolInvocation<'_>,
        provenance: crate::domain::models::ProvenanceTag,
        cancel: &CancellationToken,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        self.inner
            .publish_result(request, invocation, provenance, cancel, result)
            .await
    }

    fn validate_input(&self, tool_name: &str, input: &serde_json::Value) -> Result<(), ToolError> {
        self.inner.validate_input(tool_name, input)
    }

    fn is_parallel_safe(&self, tool_name: &str) -> bool {
        self.inner.is_parallel_safe(tool_name)
    }

    async fn set_execution_context(
        &self,
        conversation_id: String,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        activation_depth: u8,
    ) {
        self.inner
            .set_execution_context(conversation_id, checkpoint, activation_depth)
            .await;
    }
}

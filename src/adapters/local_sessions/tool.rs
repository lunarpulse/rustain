//! The registered `list_sessions` model tool.
//!
//! [`SessionTools`] decorates the daemon's own tool set when, and only when, the
//! daemon was launched with the opt-in. It adds exactly one read-only tool and
//! forwards everything else untouched, so a daemon without the opt-in composes
//! no new surface at all. `as_any` forwards too: downcasts to the composite MCP
//! adapter keep seeing it.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::errors::ToolError;
use crate::domain::events::ToolProgressEvent;
use crate::domain::models::{
    LIST_SESSIONS_TOOL_NAME, ToolCallRequest, ToolDefinition, ToolInvocation, ToolResult,
};
use crate::domain::ports::{CommandCeilings, ToolSetPort};

use super::SessionsBinding;
use super::link::{RecentSend, SendKind};
use super::lister;
use super::send_tool::{SEND_SESSION_MESSAGE_TOOL_NAME, SendSessionMessage};

pub struct SessionTools {
    inner: Arc<dyn ToolSetPort>,
    binding: SessionsBinding,
}

impl SessionTools {
    pub fn wrap(inner: Arc<dyn ToolSetPort>, binding: SessionsBinding) -> Arc<dyn ToolSetPort> {
        Arc::new(Self { inner, binding })
    }

    fn definition() -> ToolDefinition {
        ToolDefinition {
            name: LIST_SESSIONS_TOOL_NAME.to_owned(),
            description: "List the live rustain sessions of this account on this machine. \
                Each row has an opaque selector and a busy or idle state; your own row is \
                marked. Read-only: it shows no names, folders or history and sends nothing. \
                After the rows it lists your own newest sends (at most eight: target, \
                thread, message and last receipt, never the text)."
                .to_owned(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            parallel_safe: true,
        }
    }

    async fn list(&self, tool_use_id: &str, cancel: &CancellationToken) -> ToolResult {
        let own = self.binding.selector.get();
        let listing = lister::list(&self.binding.base, own.as_deref(), cancel).await;
        let (content, is_error) = match listing {
            Ok(listing) => (
                format!(
                    "{}{}",
                    lister::render_json(&listing),
                    render_recent(&self.binding.send.recent_sends())
                ),
                false,
            ),
            // The model gets the reason only: the full refusal names a local path.
            Err(refusal) => (
                format!("sessions are unavailable: {}", refusal.reason),
                true,
            ),
        };
        ToolResult {
            tool_use_id: tool_use_id.to_owned(),
            content,
            is_error,
            images: Vec::new(),
        }
    }
}

/// This session's own newest sends as text after the listing: the display ID of the target,
/// the thread and message, and the last receipt in fixed words. No body. Empty when there is
/// nothing to show.
fn render_recent(sends: &[RecentSend]) -> String {
    if sends.is_empty() {
        return String::new();
    }
    let mut text = String::from("\n\nYour recent sends, newest first:");
    for send in sends {
        let kind = match send.kind {
            SendKind::Text => "text",
            SendKind::Ask => "ask",
            SendKind::Reply => "reply",
        };
        text.push_str(&format!(
            "\n- to {} ({kind}) thread {} message {}: {}",
            send.target,
            send.thread.as_str(),
            send.message.as_str(),
            send.words()
        ));
    }
    text
}

fn is_ours(tool_name: &str) -> bool {
    tool_name == LIST_SESSIONS_TOOL_NAME
}

impl SessionTools {
    /// The send tool of this call: `None` when no sender is bound, which is every daemon
    /// that did not compose one, and then the name is an unknown tool to the inner set.
    fn sender(&self, tool_name: &str) -> Option<SendSessionMessage> {
        if tool_name == SEND_SESSION_MESSAGE_TOOL_NAME {
            self.binding.send.tool()
        } else {
            None
        }
    }

    async fn send(
        tool: SendSessionMessage,
        tool_use_id: &str,
        input: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        tool.execute(tool_use_id, input).await
    }
}

#[async_trait]
impl ToolSetPort for SessionTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        let mut tools = self.inner.available_tools();
        tools.push(Self::definition());
        if self.binding.send.tool().is_some() {
            tools.push(SendSessionMessage::definition());
        }
        tools
    }

    fn describe(&self) -> Vec<crate::domain::models::tool_descriptor::ToolDescriptor> {
        self.inner.describe()
    }

    fn health_snapshot(&self) -> crate::domain::models::HealthSummary {
        self.inner.health_snapshot()
    }

    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.inner.workspace_root()
    }

    fn swap_tier(&self) -> crate::domain::services::swap_tier::SwapTier {
        self.inner.swap_tier()
    }

    async fn prepare_detach(
        &self,
    ) -> Result<crate::domain::models::TransitionState, crate::domain::errors::TransitionError>
    {
        self.inner.prepare_detach().await
    }

    async fn receive_state(
        &self,
        state: crate::domain::models::TransitionState,
    ) -> Result<(), crate::domain::errors::TransitionError> {
        self.inner.receive_state(state).await
    }

    async fn post_transition_verify(&self) -> Result<(), crate::domain::errors::TransitionError> {
        self.inner.post_transition_verify().await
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
        if is_ours(tool_name) {
            return Ok(self.list("", &cancel).await);
        }
        if let Some(tool) = self.sender(tool_name) {
            return Self::send(tool, "", input).await;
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
        if is_ours(tool_name) {
            return Ok(self.list(tool_use_id, &cancel).await);
        }
        if let Some(tool) = self.sender(tool_name) {
            return Self::send(tool, tool_use_id, input).await;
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
        if is_ours(tool_name) {
            return Ok(self.list(tool_use_id, &cancel).await);
        }
        if let Some(tool) = self.sender(tool_name) {
            return Self::send(tool, tool_use_id, input).await;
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

    async fn execute_confined_command(
        &self,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
        ceilings: &CommandCeilings,
    ) -> Result<ToolResult, ToolError> {
        self.inner
            .execute_confined_command(tool_use_id, input, cancel, progress_tx, ceilings)
            .await
    }

    async fn publish_result(
        &self,
        request: &ToolCallRequest,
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
        if is_ours(tool_name) || self.sender(tool_name).is_some() {
            return Ok(());
        }
        self.inner.validate_input(tool_name, input)
    }

    fn is_parallel_safe(&self, tool_name: &str) -> bool {
        self.inner.is_parallel_safe(tool_name) || is_ours(tool_name)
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

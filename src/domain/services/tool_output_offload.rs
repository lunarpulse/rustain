//! Publication and read-back of offloaded tool output (Epic 23 R5, ADR-23-3-01).
//!
//! [`publish`] is the one place a finished result becomes model-visible: an oversized text
//! result is committed to the session's trusted store *first*, and only the marked excerpt
//! with its issued reference is returned. A store that cannot commit yields an error, never
//! the body and never a reference. [`read`] serves the dedicated read-back tool for the
//! calling session only.

use crate::domain::errors::ToolError;
use crate::domain::models::tool_output::{
    OffloadHandle, OffloadReadError, OffloadRequest, ReadRequest, excerpt, offload_exempt,
    render_page,
};
use crate::domain::models::{ToolCallRequest, ToolResult};
use crate::domain::ports::StoragePort;

/// Project one executed call's outcome for publication.
///
/// A result at or below the store's limit, one carrying images, a cancellation or timeout,
/// an exempt tool's result ([`offload_exempt`]), and any result of a session the store cannot hold a
/// reference for, stay exactly as produced. Both scheduler error shapes (a returned error
/// flag and a failed invocation) keep their error classification.
pub async fn publish(
    storage: &dyn StoragePort,
    conversation_id: &str,
    request: &ToolCallRequest,
    result: Result<ToolResult, ToolError>,
) -> Result<ToolResult, ToolError> {
    let Some(threshold) = storage.tool_output_threshold() else {
        return result;
    };
    if offload_exempt(&request.tool_name) {
        return result;
    }
    match result {
        Ok(out) if out.images.is_empty() && out.content.len() > threshold => {
            match keep(
                storage,
                conversation_id,
                request,
                threshold,
                &out.content,
                out.is_error,
            )
            .await?
            {
                Some(content) => Ok(ToolResult { content, ..out }),
                None => Ok(out),
            }
        }
        Err(error) if !matches!(error, ToolError::Cancelled | ToolError::Timeout) => {
            let text = error.to_string();
            if text.len() <= threshold {
                return Err(error);
            }
            match keep(storage, conversation_id, request, threshold, &text, true).await? {
                Some(content) => Err(ToolError::Other(content)),
                None => Err(error),
            }
        }
        other => other,
    }
}

/// Commit `body`, then return its excerpt (`None`: the session cannot hold a reference).
async fn keep(
    storage: &dyn StoragePort,
    conversation_id: &str,
    request: &ToolCallRequest,
    threshold: usize,
    body: &str,
    is_error: bool,
) -> Result<Option<String>, ToolError> {
    let stored = storage
        .offload_tool_output(
            conversation_id,
            OffloadRequest {
                tool_use_id: &request.id,
                tool_name: &request.tool_name,
                is_error,
                body,
            },
        )
        .await;
    match stored {
        Ok(Some(handle)) => Ok(Some(excerpt(body, &handle, threshold))),
        Ok(None) => Ok(None),
        Err(error) => {
            tracing::error!(
                tool = %request.tool_name,
                bytes = body.len(),
                "tool output could not be stored; it was withheld: {error}"
            );
            Err(ToolError::Other(format!(
                "The {}-byte output of this tool was withheld because it could not be stored \
                 ({error}); it was not given to the model.",
                body.len()
            )))
        }
    }
}

/// Serve one `ReadToolOutput` call for `conversation_id`. A reference the calling session may
/// not read is one uniform error result with no content; a lookup that succeeds for a failed
/// original is still marked as such inside the page, and is not itself an error.
pub async fn read(
    storage: &dyn StoragePort,
    conversation_id: &str,
    tool_use_id: &str,
    input: &serde_json::Value,
) -> Result<ToolResult, ToolError> {
    let request = ReadRequest::parse(input).map_err(ToolError::InvalidInput)?;
    let outcome = storage
        .read_offloaded_tool_output(
            conversation_id,
            &request.reference,
            request.offset,
            request.length,
        )
        .await;
    let (content, is_error) = match (outcome, OffloadHandle::parse(&request.reference)) {
        (Ok(page), Some(handle)) => (render_page(&handle, &page), false),
        (Ok(_), None) => (OffloadReadError::Denied.to_string(), true),
        (Err(error), _) => (error.to_string(), true),
    };
    Ok(ToolResult {
        tool_use_id: tool_use_id.to_owned(),
        content,
        is_error,
        images: Vec::new(),
    })
}

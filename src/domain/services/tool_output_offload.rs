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
use crate::domain::models::{ProvenanceTag, ToolCallRequest, ToolResult};
use crate::domain::ports::StoragePort;
use tokio_util::sync::CancellationToken;

/// Project one executed call's outcome for publication.
///
/// A result at or below the store's limit, a cancellation or timeout, an exempt tool's result
/// ([`offload_exempt`]), and any result of an explicitly nonpersisting session, stay exactly as
/// produced. A result with images counts its image payload bytes too, and one over the limit is
/// withheld (media cannot be offloaded here). The complete text is screened for credentials first:
/// a blocked result is withheld, so neither the excerpt nor a stored page can disclose it. Both scheduler error shapes (a returned error
/// flag and a failed invocation) keep their error classification.
pub async fn publish(
    storage: &dyn StoragePort,
    conversation_id: &str,
    request: &ToolCallRequest,
    provenance: ProvenanceTag,
    cancel: &CancellationToken,
    result: Result<ToolResult, ToolError>,
) -> Result<ToolResult, ToolError> {
    let Some(threshold) = storage.tool_output_threshold() else {
        return result;
    };
    if offload_exempt(&request.tool_name) {
        return result;
    }
    match result {
        Ok(out) if payload_len(&out) > threshold && !out.images.is_empty() => {
            // Typed, lossless read-back of media is outside this slice: a mixed result over
            // the limit is withheld, never sent inline and never offloaded as text alone.
            Err(ToolError::Other(format!(
                "The {}-byte output of this tool was withheld: output too large; images \
                 cannot be offloaded.",
                payload_len(&out)
            )))
        }
        Ok(out) if out.content.len() > threshold => {
            match keep(
                storage,
                conversation_id,
                &Kept {
                    request,
                    provenance,
                    cancel,
                    threshold,
                },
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
            match keep(
                storage,
                conversation_id,
                &Kept {
                    request,
                    provenance,
                    cancel,
                    threshold,
                },
                &text,
                true,
            )
            .await?
            {
                Some(content) => Err(ToolError::Other(content)),
                None => Err(error),
            }
        }
        other => other,
    }
}

/// Test-only observation of the scheduler's order of events for one call: a line
/// `<step> <call id> <detail>` appended to the file named by `RUSTAIN_TEST_TOOL_TRACE`.
/// Absent the variable (and in every build without `test-instrumentation`) nothing happens.
#[cfg(any(test, feature = "test-instrumentation"))]
pub fn trace_step(step: &str, call_id: &str, detail: &str) {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("RUSTAIN_TEST_TOOL_TRACE") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{step} {call_id} {detail}");
    }
}

/// Original payload bytes: the text plus every image's data.
fn payload_len(out: &ToolResult) -> usize {
    out.content.len() + out.images.iter().map(|i| i.data.len()).sum::<usize>()
}

/// What one commit needs besides the body.
struct Kept<'a> {
    request: &'a ToolCallRequest,
    provenance: ProvenanceTag,
    cancel: &'a CancellationToken,
    threshold: usize,
}

/// Commit `body`, then return its excerpt (`None`: the invocation is nonpersisting).
async fn keep(
    storage: &dyn StoragePort,
    conversation_id: &str,
    kept: &Kept<'_>,
    body: &str,
    is_error: bool,
) -> Result<Option<String>, ToolError> {
    let Kept {
        request,
        provenance,
        cancel,
        threshold,
    } = kept;
    // A turn cancelled while the call waited for its check commits nothing at all.
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if let Some(kind) = crate::domain::services::secret_scan::scan_for_secrets(body) {
        return Err(ToolError::Other(format!(
            "The {}-byte output of this tool was withheld because it appears to contain a \
             credential ({kind}); it was not stored and not given to the model.",
            body.len()
        )));
    }
    let stored = storage
        .offload_tool_output(
            conversation_id,
            OffloadRequest {
                tool_use_id: &request.id,
                tool_name: &request.tool_name,
                is_error,
                origin_tainted: *provenance == ProvenanceTag::SelfOriginated
                    || crate::domain::models::tool_output::result_taints_context(
                        &request.tool_name,
                        &request.input,
                        is_error,
                    ),
                body,
            },
        )
        .await;
    match stored {
        Ok(Some(handle)) => {
            if cancel.is_cancelled() {
                // Cancelled while committing: the reference is retired, never published.
                storage
                    .withdraw_tool_output(conversation_id, handle.as_str())
                    .await;
                return Err(ToolError::Cancelled);
            }
            Ok(Some(excerpt(body, &handle, *threshold)))
        }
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
        // The page keeps the producer's own classification: a failed original stays an error.
        (Ok(page), Some(handle)) => (render_page(&handle, &page), page.is_error),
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

/// Whether any tool result in the rows given to the provider carries a reference whose
/// producer raised the context taint. The receipt in the trusted store is the authenticated
/// record; a reference whose classification cannot be established counts as tainted.
pub async fn history_taints_context(
    storage: &dyn StoragePort,
    conversation_id: &str,
    messages: &[crate::domain::models::Message],
) -> bool {
    let mut seen = std::collections::HashSet::new();
    for handle in messages
        .iter()
        .flat_map(|m| &m.tool_results)
        .filter_map(|r| crate::domain::models::tool_output::carried_handle(&r.content))
    {
        if seen.insert(handle.clone())
            && storage
                .tool_output_taint(conversation_id, handle.as_str())
                .await
                != Some(false)
        {
            return true;
        }
    }
    false
}

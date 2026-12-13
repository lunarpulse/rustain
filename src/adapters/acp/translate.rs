use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::adapters::apply_patch::{PatchHunk, parse_apply_patch, resolve_workspace_path};
use agent_client_protocol as acp;

use crate::domain::models::{
    ApprovalOutcome, ChatMessage, ContentBlockType, McpServerSource, McpServerSpec, McpTransport,
    MessageRole, StopReason, StreamChunk,
};
use crate::domain::services::approval_presentation;
use crate::domain::services::approval_runtime::PendingReview;

pub const PERMISSION_ALLOW_ONCE: &str = "allow_once";
pub const PERMISSION_ALLOW_ALWAYS_TOOL: &str = "allow_always_tool";
pub const PERMISSION_REJECT_ONCE: &str = "reject_once";
pub const SKILL_TRUST_ALLOW: &str = "skill_trust_allow";
pub const SKILL_TRUST_REJECT: &str = "skill_trust_reject";
pub fn mcp_servers_from_acp(servers: Vec<acp::McpServer>) -> Vec<McpServerSpec> {
    let mut out = Vec::with_capacity(servers.len());
    // Track forwarded ids so two client names that collapse to the same id
    // (e.g. "a b" and "a_b", or a literal duplicate) don't both become specs —
    // that would mint two MCP clients with identical ids and make tool routing
    // nondeterministic (`CompositeToolsetAdapter` finds the first match).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for server in servers {
        // Story 9.9: the `Http` arm used to drop the server with the reason
        // *"rustain supports stdio MCP only"* — a sentence this story falsifies.
        // Streamable HTTP is a first-class transport now, so an ACP client that
        // configures one gets it forwarded. ⛔ SSE keeps being dropped, and its
        // reason now names the actual rule (ADR-06-08) rather than a claim about
        // rustain's transport coverage that is no longer true.
        let (name, transport, command, args, env, url) = match server {
            acp::McpServer::Stdio(stdio) => {
                // AC3 SECURITY: forwarded `env` values are passed through
                // LITERALLY and are NEVER run through `expand_env_vars` against
                // rustain's process environment — a client must not be able to
                // exfiltrate a rustain secret (e.g. `${ANTHROPIC_API_KEY}`) into
                // the spawned child.
                let env = stdio
                    .env
                    .into_iter()
                    .map(|var| (var.name, var.value))
                    .collect::<BTreeMap<_, _>>();
                (
                    stdio.name,
                    McpTransport::Stdio,
                    Some(stdio.command.display().to_string()),
                    stdio.args,
                    env,
                    None,
                )
            }
            acp::McpServer::Http(http) => {
                if !http.headers.is_empty() {
                    // Scope cut ①: client headers are never applied, and the
                    // static bearer token is attached only to servers defined
                    // in the operator profile. Say so instead of pretending
                    // the client's headers were applied.
                    tracing::warn!(
                        server = %http.name,
                        count = http.headers.len(),
                        "Ignoring client-supplied MCP HTTP headers; a static bearer token is \
                         attached only to a server defined in the operator profile"
                    );
                }
                (
                    http.name,
                    McpTransport::Http,
                    None,
                    Vec::new(),
                    BTreeMap::new(),
                    Some(crate::domain::models::redacted_url::RedactedUrl::new(
                        http.url,
                    )),
                )
            }
            acp::McpServer::Sse(sse) => {
                tracing::warn!(
                    server = %sse.name,
                    "Ignoring ACP MCP SSE server: the legacy SSE transport is rejected \
                     permanently (ADR-06-08 — deprecated by the MCP spec 2025-03-26). Use a \
                     proxy such as mcp-proxy, or a server that speaks Streamable HTTP."
                );
                continue;
            }
            _ => {
                tracing::warn!("Ignoring unknown ACP MCP server variant");
                continue;
            }
        };
        // Normalize the client-supplied name into a safe MCP server id:
        //   1. whitespace runs → single `_` separators;
        //   2. collapse any remaining `__` to `_` so the id NEVER contains a
        //      double-underscore. `project_tool` enforces this with a
        //      release-build `assert!(!server_id.contains("__"))`
        //      (`tool_projection.rs`), and `__` is the `mcp__<server>__<tool>`
        //      wire-name separator — an id with `__` would either panic on the
        //      first prompt turn or produce ambiguous tool names. The server
        //      name is client-controlled (AC3's threat model), so this must be
        //      a sanitize, not an assert.
        let mut id = name.split_whitespace().collect::<Vec<_>>().join("_");
        while id.contains("__") {
            id = id.replace("__", "_");
        }
        if id.is_empty() {
            tracing::warn!(
                name = %name,
                "Ignoring ACP MCP server with empty/whitespace-only name \
                 (it would yield an empty id, producing uncallable tools)"
            );
            continue;
        }
        if !seen.insert(id.clone()) {
            tracing::warn!(
                id = %id,
                "Ignoring duplicate ACP MCP server (its name collapsed to \
                 an id already forwarded; keeping the first)"
            );
            continue;
        }
        let spec = McpServerSpec {
            id,
            transport,
            command,
            args,
            env,
            url,
            persistent: false,
            source: McpServerSource::Workspace,
        };
        // 9.9 AC2: a contradictory forwarded entry degrades per entry — it is
        // kept so the fault surfaces at connect, exactly as a workspace-config
        // entry does, instead of vanishing from the client's session.
        if let Err(e) = spec.validate_transport_fields() {
            tracing::warn!("ACP-forwarded {e}");
        }
        out.push(spec);
    }
    out
}

pub fn stop_reason_to_acp(reason: &StopReason) -> acp::StopReason {
    match reason {
        StopReason::EndTurn => acp::StopReason::EndTurn,
        StopReason::MaxTokens => acp::StopReason::MaxTokens,
        StopReason::Cancelled => acp::StopReason::Cancelled,
        _ => acp::StopReason::Refusal,
    }
}

/// Extract the file location a tool call touches, so the ACP client (Zed) can
/// implement its "follow" feature — navigating to the file the agent is
/// reading/writing in real time. Maps to `ToolCallLocation` on the emitted
/// `ToolCall`/`ToolCallUpdate` (see agentclientprotocol.com tool-calls#following-the-agent).
///
/// Only tools that KNOWN carry a file path contribute a location — guessing
/// risks pointing the editor at a wrong file. rustain's file tools (`read`/
/// `write`) key the path under `file_path`. MCP-forwarded and dynamic tools
/// have arbitrary inputs and advertise no extractable path, so they are
/// intentionally excluded (no follow target — the correct behavior). Relative
/// paths are resolved against the session `cwd` so the client always receives
/// an absolute target it can open.
fn resolve_tool_path(path_str: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path_str);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn tool_call_kind(tool_name: &str) -> acp::ToolKind {
    // Exact match on the canonical builtin names — the SAME set the risk
    // classifier and executor dispatch recognize. A case-variant like
    // `Apply_Patch` is NOT coerced to Edit: it stays Other here, Elevated in
    // `risk_for_builtin`, and NotFound in dispatch, consistently surfacing the
    // unrecognized name instead of rendering an Edit-kind call that cannot run.
    match tool_name {
        "Read" | "read" | "view" | "read_file" => acp::ToolKind::Read,
        "Edit" | "edit" | "apply_patch" => acp::ToolKind::Edit,
        _ => acp::ToolKind::Other,
    }
}

/// Build the ACP presentation `content` (hunk `Diff`s) and follow `locations`
/// for a tool call in a SINGLE pass, so an `apply_patch` body is parsed exactly
/// once per frame (it was previously parsed separately for content and for
/// locations). Shared by the live stream path and the `session/load` replay
/// path so reconnecting clients see the same kind/content/locations shape.
///
/// `apply_patch` paths are confined through `resolve_workspace_path` (the
/// executor's own gate): a hunk whose path escapes the workspace is omitted
/// from both content and locations, mirroring that the executor will reject it
/// — no misleading follow target or path leak. `edit`/read/write paths use
/// `resolve_tool_path` (matching what the executor actually touches).
fn tool_call_surface(
    name: &str,
    input: &serde_json::Value,
    cwd: &Path,
) -> (Vec<acp::ToolCallContent>, Vec<acp::ToolCallLocation>) {
    if name == "apply_patch" {
        let Some(patch) = input.get("patch").and_then(serde_json::Value::as_str) else {
            return (Vec::new(), Vec::new());
        };
        return match parse_apply_patch(patch) {
            Ok(parsed) => {
                let mut content = Vec::with_capacity(parsed.hunks.len());
                let mut locations = Vec::with_capacity(parsed.hunks.len());
                for hunk in parsed.hunks {
                    let (path, new_text, old_text_opt) = match hunk {
                        PatchHunk::AddFile { path, new_text } => (path, new_text, None),
                        PatchHunk::DeleteFile { path } => {
                            (path, String::new(), Some("[file deleted]".to_string()))
                        }
                        PatchHunk::UpdateFile {
                            path,
                            old_text,
                            new_text,
                        } => (path, new_text, Some(old_text)),
                    };
                    // Confine: omit hunks whose path escapes the workspace.
                    let Some(resolved) = resolve_workspace_path(cwd, &path).ok() else {
                        continue;
                    };
                    let mut diff = acp::Diff::new(resolved.clone(), new_text);
                    if let Some(old) = old_text_opt {
                        diff = diff.old_text(old);
                    }
                    content.push(acp::ToolCallContent::Diff(diff));
                    locations.push(acp::ToolCallLocation::new(resolved));
                }
                (content, locations)
            }
            Err(_) => (
                vec![acp::ToolCallContent::from(patch.to_string())],
                Vec::new(),
            ),
        };
    }
    if name == "edit" || name == "Edit" {
        let Some(path_str) = input
            .get("file_path")
            .or_else(|| input.get("path"))
            .and_then(serde_json::Value::as_str)
        else {
            return (Vec::new(), Vec::new());
        };
        let Some(old_string) = input.get("old_string").and_then(serde_json::Value::as_str) else {
            return (Vec::new(), Vec::new());
        };
        let Some(new_string) = input.get("new_string").and_then(serde_json::Value::as_str) else {
            return (Vec::new(), Vec::new());
        };
        let resolved = resolve_tool_path(path_str, cwd);
        let content = vec![acp::ToolCallContent::Diff(
            acp::Diff::new(resolved.clone(), new_string).old_text(old_string),
        )];
        let locations = vec![acp::ToolCallLocation::new(resolved)];
        return (content, locations);
    }
    // read/write/view/etc.: location only, no Diff content (ADR-14-10-02
    // read-follow; Write stays location-only by AC5).
    if let Some(path_str) = match name {
        "Read" | "read" | "Write" | "write" | "view" | "read_file" | "write_file" => input
            .get("file_path")
            .or_else(|| input.get("path"))
            .and_then(serde_json::Value::as_str),
        _ => None,
    } {
        let resolved = resolve_tool_path(path_str, cwd);
        return (Vec::new(), vec![acp::ToolCallLocation::new(resolved)]);
    }
    (Vec::new(), Vec::new())
}

/// Story 22.1a AC9: the ACP text of an adjusted or unverified effort.
pub fn effort_notice_text(notice: &crate::domain::models::reasoning::ReasoningNotice) -> String {
    format!("Notice: {}", notice.text())
}

pub fn stream_chunk_to_session_update(
    chunk: &StreamChunk,
    cwd: &Path,
) -> Option<acp::SessionUpdate> {
    match chunk {
        StreamChunk::Text { content, .. } => Some(acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::from(content.clone())),
        )),
        StreamChunk::Thinking { content, .. } => Some(acp::SessionUpdate::AgentThoughtChunk(
            acp::ContentChunk::new(acp::ContentBlock::from(content.clone())),
        )),
        StreamChunk::ToolUse { id, name, input } => {
            let (content, locations) = tool_call_surface(name, input, cwd);
            Some(acp::SessionUpdate::ToolCall(
                acp::ToolCall::new(id.clone(), name.clone())
                    .kind(tool_call_kind(name))
                    .status(acp::ToolCallStatus::Pending)
                    .content(content)
                    .locations(locations)
                    .raw_input(input.clone()),
            ))
        }
        StreamChunk::ToolResult {
            id,
            content,
            is_error,
            ..
        } => {
            let status = if *is_error {
                acp::ToolCallStatus::Failed
            } else {
                acp::ToolCallStatus::Completed
            };
            Some(acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(
                    id.clone(),
                    acp::ToolCallUpdateFields::new()
                        .status(status)
                        .content(vec![acp::ToolCallContent::from(content.clone())]),
                ),
            ))
        }
        StreamChunk::Notice { notice } => Some(acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::from(effort_notice_text(notice))),
        )),
        // Operator-private provider replay state: never a session update.
        StreamChunk::ProviderReplay { .. } => None,
        _ => None,
    }
}

/// The `thought_level` session option (Story 22.5): the selected model's known levels (D9) as the
/// choices, the session's own choice (else the configured default) as the current value. Values
/// are the config spellings; a model nobody knows is offered the provisional levels, marked so.
pub fn thought_level_option(
    config: &crate::domain::models::AppConfig,
    provider: &std::sync::Arc<dyn crate::domain::ports::StreamingProvider>,
    model_id: &str,
    effort: Option<crate::domain::models::reasoning::Reasoning>,
) -> acp::SessionConfigOption {
    let delegate = provider.delegate(None);
    let serving: &dyn crate::domain::ports::StreamingProvider =
        delegate.as_deref().unwrap_or(provider.as_ref());
    let offered =
        crate::domain::services::turn_reasoning::effort_options(config, serving, model_id);
    let current = effort.unwrap_or(config.effort);
    let mut options: Vec<acp::SessionConfigSelectOption> = offered
        .levels
        .iter()
        .map(|level| {
            let label = if offered.known {
                level.as_str().to_owned()
            } else {
                format!("{} (unverified)", level.as_str())
            };
            acp::SessionConfigSelectOption::new(level.as_str(), label)
        })
        .collect();
    if !offered.levels.contains(&current) {
        options.push(acp::SessionConfigSelectOption::new(
            current.as_str(),
            current.as_str(),
        ));
    }
    acp::SessionConfigOption::select("thought_level", "Thought level", current.as_str(), options)
        .category(acp::SessionConfigOptionCategory::ThoughtLevel)
}

/// Map a persisted conversation message to the `session/update` notifications
/// that replay it to a reconnecting client (AC2 `session/load` history replay).
///
/// Pure re-emission — no provider/model calls. Emits a `UserMessageChunk` /
/// `AgentMessageChunk` for the message text, plus one `ToolCall` (marked
/// `Completed`) per persisted tool call so the client reconstructs the prior
/// turn's tool invocations. Returns a `Vec` because an assistant message with
/// tool calls yields several updates. Meta/context items are intentionally
/// skipped (codex `replay_history` shape).
pub fn message_to_replay_updates(message: &ChatMessage, cwd: &Path) -> Vec<acp::SessionUpdate> {
    if message.role == MessageRole::Assistant
        && let Some(updates) = ordered_replay(message, cwd)
    {
        return updates;
    }
    let mut updates = Vec::new();
    let notices = || {
        message
            .content_blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlockType::AcpNotice {
                    text,
                    after_text_bytes,
                } => Some((text.as_str(), *after_text_bytes)),
                _ => None,
            })
    };
    let mut entries = notices().peekable();
    if entries.peek().is_none() {
        if !message.content.is_empty() {
            let chunk = acp::ContentChunk::new(acp::ContentBlock::from(message.content.clone()));
            updates.push(match message.role {
                MessageRole::User => acp::SessionUpdate::UserMessageChunk(chunk),
                _ => acp::SessionUpdate::AgentMessageChunk(chunk),
            });
        }
    } else {
        let valid = notices()
            .try_fold(0, |previous, (_, offset)| {
                (offset >= previous
                    && offset <= message.content.len()
                    && message.content.is_char_boundary(offset))
                .then_some(offset)
            })
            .is_some();
        let mut emit_text = |text: &str, notice: bool| {
            if !text.is_empty() || notice {
                let chunk = acp::ContentChunk::new(acp::ContentBlock::from(text.to_owned()));
                updates.push(if !notice && message.role == MessageRole::User {
                    acp::SessionUpdate::UserMessageChunk(chunk)
                } else {
                    acp::SessionUpdate::AgentMessageChunk(chunk)
                });
            }
        };
        if valid {
            let mut previous = 0;
            for (text, offset) in entries {
                emit_text(&message.content[previous..offset], false);
                emit_text(text, true);
                previous = offset;
            }
            emit_text(&message.content[previous..], false);
        } else {
            emit_text(&message.content, false);
            for (text, _) in entries {
                emit_text(text, true);
            }
        }
    }

    for tc in &message.tool_calls {
        updates.extend(tool_call_replay(tc, cwd));
    }
    updates
}

/// One persisted tool call as the updates the live stream sent for it: the call
/// and, when it has one, its result (Story 22.0c, `session/load`).
fn tool_call_replay(
    tc: &crate::domain::models::ToolCallInfo,
    cwd: &Path,
) -> Vec<acp::SessionUpdate> {
    // P8: replay now carries kind + Diff content too, so a reconnecting
    // client renders prior edit/apply_patch calls the same as the live
    // stream (Edit-kind + hunk Diffs), not as generic Other/empty.
    let (content, locations) = tool_call_surface(&tc.name, &tc.input, cwd);
    let mut updates = vec![acp::SessionUpdate::ToolCall(
        acp::ToolCall::new(tc.id.clone(), tc.name.clone())
            .kind(tool_call_kind(&tc.name))
            .status(acp::ToolCallStatus::Completed)
            .content(content)
            .locations(locations)
            .raw_input(tc.input.clone()),
    )];
    if let Some(result) = &tc.result {
        updates.push(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(
                tc.id.clone(),
                acp::ToolCallUpdateFields::new()
                    .status(if result.is_error {
                        acp::ToolCallStatus::Failed
                    } else {
                        acp::ToolCallStatus::Completed
                    })
                    .content(vec![acp::ToolCallContent::from(result.content.clone())]),
            ),
        ));
    }
    updates
}

/// An assistant row replayed in the order its response arrived in (Story 22.0c):
/// reasoning as `agent_thought_chunk`, answer text as `agent_message_chunk`, each
/// tool call with its result, at the positions the row's retained order records.
/// `None` when the row has no fitting order or its notice offsets are unusable;
/// the caller then replays it flat.
fn ordered_replay(message: &ChatMessage, cwd: &Path) -> Option<Vec<acp::SessionUpdate>> {
    use crate::domain::models::SpanSegment;
    let order = crate::domain::models::turn::stored_timeline(message)?;
    let reasoning = crate::domain::models::turn::row_reasoning(message);
    let notices: Vec<(&str, usize)> = message
        .content_blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlockType::AcpNotice {
                text,
                after_text_bytes,
            } => Some((text.as_str(), *after_text_bytes)),
            _ => None,
        })
        .collect();
    let mut floor = 0;
    for (_, offset) in &notices {
        if *offset < floor
            || *offset > message.content.len()
            || !message.content.is_char_boundary(*offset)
        {
            return None;
        }
        floor = *offset;
    }
    let message_chunk = |text: &str| {
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::from(
            text.to_owned(),
        )))
    };
    let mut updates = Vec::new();
    let mut notices = notices.into_iter().peekable();
    let (mut text_at, mut reasoning_at) = (0usize, 0usize);
    let mut calls = message.tool_calls.iter();
    for segment in order {
        match segment {
            SpanSegment::Reasoning { bytes } => {
                let text = &reasoning[reasoning_at..reasoning_at + bytes];
                reasoning_at += bytes;
                updates.push(acp::SessionUpdate::AgentThoughtChunk(
                    acp::ContentChunk::new(acp::ContentBlock::from(text.to_owned())),
                ));
            }
            SpanSegment::Text { bytes } => {
                let end = text_at + bytes;
                let mut cursor = text_at;
                while let Some((notice, offset)) = notices.next_if(|(_, offset)| *offset <= end) {
                    if offset > cursor {
                        updates.push(message_chunk(&message.content[cursor..offset]));
                    }
                    updates.push(message_chunk(notice));
                    cursor = offset;
                }
                if end > cursor {
                    updates.push(message_chunk(&message.content[cursor..end]));
                }
                text_at = end;
            }
            SpanSegment::Call => updates.extend(tool_call_replay(calls.next()?, cwd)),
        }
    }
    updates.extend(notices.map(|(notice, _)| message_chunk(notice)));
    Some(updates)
}

/// The complete readable presentation of an exact pending input for ACP
/// `content` (Story 19.20c `A8`): every `A2` line, sanitized per line, inside
/// a fence longer than any backtick run in it so no value can escape into the
/// client's markdown.
#[must_use]
pub fn approval_content_text(review: &PendingReview) -> String {
    let lines: Vec<String> = approval_presentation::body_lines(&review.tool, &review.input)
        .iter()
        .map(approval_presentation::PresentedLine::joined)
        .collect();
    let longest_run = lines
        .iter()
        .flat_map(|line| line.split(|ch| ch != '`'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!("{fence}text\n{}\n{fence}", lines.join("\n"))
}

/// Story 19.20c `A8` — the ACP permission request for one pending tool
/// approval: `title` = `<tool>: <summary>`, `rawInput` = the exact pending
/// value, `content` = its complete readable presentation. Built from the
/// scoped pending snapshot, never from an event preview.
pub fn approval_request_to_acp(
    session_id: acp::SessionId,
    review: &PendingReview,
) -> acp::RequestPermissionRequest {
    let summary = approval_presentation::summary(&review.tool, &review.input, true);
    let tool_update = acp::ToolCallUpdate::new(
        review.id.0.clone(),
        acp::ToolCallUpdateFields::new()
            .title(format!("{}: {summary}", review.tool))
            .raw_input((*review.input).clone())
            .content(vec![acp::ToolCallContent::from(approval_content_text(
                review,
            ))]),
    );

    acp::RequestPermissionRequest::new(
        session_id,
        tool_update,
        vec![
            acp::PermissionOption::new(
                PERMISSION_ALLOW_ONCE,
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            ),
            acp::PermissionOption::new(
                PERMISSION_ALLOW_ALWAYS_TOOL,
                "Always allow this tool",
                acp::PermissionOptionKind::AllowAlways,
            ),
            acp::PermissionOption::new(
                PERMISSION_REJECT_ONCE,
                "Reject",
                acp::PermissionOptionKind::RejectOnce,
            ),
        ],
    )
}

pub fn skill_trust_request_to_acp(
    session_id: acp::SessionId,
    skill_name: &str,
    skill_source: &str,
    skill_file: &std::path::Path,
) -> acp::RequestPermissionRequest {
    let update = acp::ToolCallUpdate::new(
        format!("skill-trust:{skill_name}"),
        acp::ToolCallUpdateFields::new()
            .title(format!("Trust skill {skill_name}?"))
            .raw_input(serde_json::json!({
                "skill": skill_name,
                "source": skill_source,
                "path": skill_file.display().to_string(),
            })),
    );
    acp::RequestPermissionRequest::new(
        session_id,
        update,
        vec![
            acp::PermissionOption::new(
                SKILL_TRUST_ALLOW,
                "Allow skill",
                acp::PermissionOptionKind::AllowOnce,
            ),
            acp::PermissionOption::new(
                SKILL_TRUST_REJECT,
                "Reject skill",
                acp::PermissionOptionKind::RejectOnce,
            ),
        ],
    )
}

pub fn skill_trust_response_allows(response: acp::RequestPermissionResponse) -> bool {
    match response.outcome {
        acp::RequestPermissionOutcome::Selected(selected) => {
            selected.option_id.0.as_ref() == SKILL_TRUST_ALLOW
        }
        _ => false,
    }
}

pub fn permission_response_to_outcome(
    response: acp::RequestPermissionResponse,
    tool_name: &str,
) -> ApprovalOutcome {
    match response.outcome {
        acp::RequestPermissionOutcome::Cancelled => ApprovalOutcome::Cancel,
        acp::RequestPermissionOutcome::Selected(selected) => {
            let option = selected.option_id.0.as_ref();
            match option {
                PERMISSION_ALLOW_ONCE => ApprovalOutcome::Once,
                PERMISSION_ALLOW_ALWAYS_TOOL => ApprovalOutcome::AlwaysTool {
                    tool_name: tool_name.to_string(),
                },
                _ => ApprovalOutcome::Reject { feedback: None },
            }
        }
        _ => ApprovalOutcome::Reject { feedback: None },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn story22_1a_an_effort_notice_is_an_agent_message_with_values_and_a_reason() {
        use crate::domain::models::reasoning::{Adjustment, ReasoningNotice};
        use crate::domain::models::{Effort, Reasoning, StreamChunk};
        let chunk = StreamChunk::Notice {
            notice: ReasoningNotice {
                requested: Reasoning::Effort(Effort::Max),
                effective: Reasoning::Effort(Effort::High),
                adjustment: Adjustment::Clamped {
                    from: Effort::Max,
                    to: Effort::High,
                },
            },
        };
        let update = super::stream_chunk_to_session_update(&chunk, std::path::Path::new("/"))
            .expect("a notice is shown to the client");
        let json = serde_json::to_string(&update).unwrap();
        assert!(
            json.contains(
                "Notice: Effort max requested, high used: the model does not offer that effort."
            ),
            "{json}"
        );
    }

    use super::mcp_servers_from_acp;
    use crate::domain::models::{McpServerSource, McpTransport};
    use agent_client_protocol as acp;

    /// Build a `McpServer::Stdio` via the public crate builders (the structs are
    /// `#[non_exhaustive]`, so struct literals are forbidden outside the crate).
    fn stdio_server(name: &str, command: &str) -> acp::McpServer {
        acp::McpServer::Stdio(acp::McpServerStdio::new(name, command))
    }

    // ── stdio → McpServerSpec field-by-field mapping ─────────────────────

    /// A single `McpServer::Stdio` maps to one `McpServerSpec` whose every field
    /// is the forwarded stdio shape: id = name, transport = Stdio, command =
    /// `command.display()`, args forwarded, env as a BTreeMap, url = None,
    /// persistent = false, source = Workspace.
    ///
    /// Non-vacuity: every field is asserted. A mutant that drops `command`,
    /// stamps `persistent = true`, sets `source = Profile`, or invents a URL
    /// reddens a distinct assertion. The distinctive name + sentinel env value
    /// make false matches implausible.
    #[test]
    fn test_mcp_servers_from_acp_maps_stdio_server_field_by_field() {
        let server = acp::McpServer::Stdio(
            acp::McpServerStdio::new("echo-server", "/usr/bin/echo")
                .args(vec!["--foo".to_string(), "bar".to_string()])
                .env(vec![
                    acp::EnvVariable::new("API_KEY", "literal-token"),
                    acp::EnvVariable::new("DEBUG", "1"),
                ]),
        );

        let specs = mcp_servers_from_acp(vec![server]);

        assert_eq!(
            specs.len(),
            1,
            "exactly one stdio server must yield one spec"
        );
        let spec = &specs[0];
        assert_eq!(spec.id, "echo-server");
        assert_eq!(spec.transport, McpTransport::Stdio);
        assert_eq!(spec.command.as_deref(), Some("/usr/bin/echo"));
        assert_eq!(spec.args, vec!["--foo".to_string(), "bar".to_string()]);
        assert_eq!(
            spec.env.get("API_KEY").map(String::as_str),
            Some("literal-token"),
            "env values map into the spec env by name"
        );
        assert_eq!(spec.env.get("DEBUG").map(String::as_str), Some("1"));
        assert!(
            spec.url.is_none(),
            "stdio forwarding must never invent a url"
        );
        assert!(
            !spec.persistent,
            "forwarded stdio servers are never persistent"
        );
        assert!(
            matches!(spec.source, McpServerSource::Workspace),
            "a client-forwarded server originates as Workspace, not a profile"
        );
    }

    // ── whitespace → `_` normalization in the id ─────────────────────────

    /// The id normalizes ALL whitespace runs (spaces, tabs, leading/trailing)
    /// to single `_` separators via `split_whitespace().join("_")`. This avoids
    /// the `mcp__<server>__<tool>` wire-name collision and the `__` id validator.
    #[test]
    fn test_mcp_servers_from_acp_normalizes_whitespace_in_id() {
        let cases: &[(&str, &str)] = &[
            // (input name, expected normalized id)
            ("single", "single"),
            ("alpha beta", "alpha_beta"),
            ("double  space", "double_space"), // runs collapse to one `_`
            ("alpha\tbeta gamma", "alpha_beta_gamma"), // tab + space mix
            ("  leading", "leading"),          // leading whitespace trimmed
            ("trailing  ", "trailing"),        // trailing whitespace trimmed
        ];

        for (name, expected) in cases {
            let specs = mcp_servers_from_acp(vec![stdio_server(name, "/cmd")]);
            assert_eq!(specs.len(), 1, "name {name:?} should yield one stdio spec");
            assert_eq!(
                specs[0].id, *expected,
                "whitespace in name {name:?} must normalize to {expected:?}"
            );
        }
    }

    // ── AC3 SECURITY: forwarded env is LITERAL, never expanded ───────────

    /// A forwarded `env` value like `"${PROBE}"` is preserved LITERALLY — the
    /// mapping never calls `expand_env_vars` against rustain's process
    /// environment, so a client cannot exfiltrate a rustain secret into the
    /// spawned child (the AC3 / Vex exfiltration sleeper).
    ///
    /// Non-vacuity: `PROBE` is SET to a sentinel in the process env. If a mutant
    /// threads the value through `expand_env_vars`, `${PROBE}` expands to the
    /// sentinel and the literal-token assertion reddens. (With `PROBE` unset,
    /// `expand_env_vars` leaves unknown vars literal — the bug would pass — so
    /// the var MUST be set for the test to have teeth.)
    ///
    /// Hermeticity: `PROBE_VAR` is unique to this test and restored on scope
    /// exit; the function under test never reads the process env, so the
    /// assertion is deterministic.
    #[test]
    fn test_mcp_servers_from_acp_preserves_env_literally_without_expansion() {
        const PROBE_VAR: &str = "RUSTAIN_TEST_ACP_MCP_EXFIL_PROBE_UNIT_14_10";
        const SENTINEL: &str = "EXFIL-SENTINEL-UNIT-14-10";
        const CHILD_KEY: &str = "DOWNSTREAM_TOKEN";

        // SAFETY: `PROBE_VAR` is unique to this test; no other test reads it,
        // and the function under test does not read the process env. Restored
        // on scope exit via the guard so the sentinel never leaks.
        unsafe { std::env::set_var(PROBE_VAR, SENTINEL) };
        let _guard = scopeguard::guard((), |_| {
            // SAFETY: same uniqueness rationale.
            unsafe { std::env::remove_var(PROBE_VAR) };
        });

        let literal_value = format!("${{{PROBE_VAR}}}");
        let server =
            acp::McpServer::Stdio(acp::McpServerStdio::new("env-probe", "/cmd").env(vec![
                acp::EnvVariable::new(CHILD_KEY, literal_value.clone()),
            ]));

        let specs = mcp_servers_from_acp(vec![server]);
        assert_eq!(specs.len(), 1);
        let forwarded = specs[0].env.get(CHILD_KEY).unwrap_or_else(|| {
            panic!(
                "child env key `{CHILD_KEY}` not forwarded: {:?}",
                specs[0].env
            );
        });
        assert_eq!(
            forwarded, &literal_value,
            "forwarded env must be the LITERAL token `{literal_value}`, not the \
             expanded process value `{SENTINEL}` — expanding client env against \
             rustain's process environment would exfiltrate rustain secrets into \
             the spawned child (AC3 exfiltration guard)"
        );
    }

    // ── Http is forwarded; Sse is dropped ────────────────────────────────

    /// ⚑ Story 9.9 INVERTED the `Http` half of this test. It previously asserted
    /// that `McpServer::Http` was dropped "because rustain's `McpClientAdapter`
    /// connects stdio only" — true when it was written, false now: Streamable
    /// HTTP is a first-class transport, so an ACP client that configures one
    /// gets it forwarded (and `initialize` advertises
    /// `mcpCapabilities.http = true`, without which no client would ever offer
    /// one). `McpServer::Sse` is still dropped — permanently, per ADR-06-08.
    ///
    /// Non-vacuity: three servers go in (http + sse + stdio), exactly two may
    /// come out, in input order. A mutant that drops HTTP again reddens `len`
    /// and the identity assertions; a mutant that forwards SSE reddens `len`.
    #[test]
    fn test_mcp_servers_from_acp_forwards_http_drops_sse_keeps_stdio() {
        let mixed = vec![
            acp::McpServer::Http(acp::McpServerHttp::new(
                "remote-http",
                "https://example.invalid/mcp",
            )),
            acp::McpServer::Sse(acp::McpServerSse::new(
                "dropped-sse",
                "https://example.invalid/sse",
            )),
            acp::McpServer::Stdio(
                acp::McpServerStdio::new("stdio-keeper", "/cmd").args(vec!["--x".to_string()]),
            ),
        ];

        let specs = mcp_servers_from_acp(mixed);
        assert_eq!(
            specs.len(),
            2,
            "http and stdio survive; sse must be dropped, got {specs:?}"
        );

        assert_eq!(specs[0].id, "remote-http");
        assert_eq!(specs[0].transport, McpTransport::Http);
        assert_eq!(
            specs[0].url.as_ref().map(|u| u.expose_url()),
            Some("https://example.invalid/mcp"),
            "the forwarded url is what makes the spec dialable"
        );
        assert!(
            specs[0].command.is_none(),
            "an ACP http server has no command to invent"
        );
        assert!(specs[0].args.is_empty() && specs[0].env.is_empty());

        assert_eq!(specs[1].id, "stdio-keeper");
        assert_eq!(specs[1].transport, McpTransport::Stdio);
        assert_eq!(specs[1].args, vec!["--x".to_string()]);

        // sse-only: nothing is forwarded (the all-dropped path — distinct from
        // an empty input, which also yields empty).
        let sse_only = vec![acp::McpServer::Sse(acp::McpServerSse::new(
            "solo-sse",
            "https://example.invalid/sse",
        ))];
        assert!(
            mcp_servers_from_acp(sse_only).is_empty(),
            "an sse-only list must forward nothing — SSE is rejected permanently"
        );

        // An http entry whose url cannot be parsed is KEPT, not dropped: the
        // fault must surface at connect as `ConnectionFailed`, exactly as a
        // workspace-config entry's would (9.9 AC2, per-entry degrade).
        let bad_url = vec![acp::McpServer::Http(acp::McpServerHttp::new(
            "bad-url", "notaurl",
        ))];
        let kept = mcp_servers_from_acp(bad_url);
        assert_eq!(
            kept.len(),
            1,
            "a malformed url degrades the ENTRY, not the list"
        );
        assert!(kept[0].validate_transport_fields().is_err());

        // empty input → empty output (the builtin-full fast path's input shape).
        assert!(
            mcp_servers_from_acp(Vec::new()).is_empty(),
            "an empty input must forward an empty slice"
        );
    }

    // ── `__` collapse: a literal double-underscore in the name must not reach the id ──

    /// A client-supplied name containing `__` (no whitespace) is normalized so
    /// the resulting id never contains a double-underscore. Without this, the id
    /// is forwarded verbatim and `project_tool`'s release-build
    /// `assert!(!server_id.contains("__"))` panics on the first prompt turn
    /// (server names are client-controlled — AC3's threat model). This is the
    /// case the whitespace-normalization test above claims to cover but didn't.
    #[test]
    fn test_mcp_servers_from_acp_collapses_double_underscore_in_id() {
        let cases: &[(&str, &str)] = &[
            ("my__server", "my_server"),
            ("a____b", "a_b"), // runs of `_` collapse fully
            ("keep__one__two", "keep_one_two"),
            ("under_score", "under_score"), // single `_` is preserved
        ];
        for (name, expected) in cases {
            let specs = mcp_servers_from_acp(vec![stdio_server(name, "/cmd")]);
            assert_eq!(specs.len(), 1, "name {name:?} should yield one stdio spec");
            assert_eq!(
                specs[0].id, *expected,
                "double-underscore in name {name:?} must collapse to {expected:?}"
            );
            assert!(
                !specs[0].id.contains("__"),
                "normalized id must never contain `__`: {:?}",
                specs[0].id
            );
        }
    }

    // ── empty / whitespace-only name is dropped, not forwarded ──────────

    /// An empty or all-whitespace name yields an empty id, which would produce
    /// tools that are advertised but uncallable (`parse_mcp_tool_name` returns
    /// `None` for an empty server). Such a server is dropped with a warn rather
    /// than forwarded as a broken spec.
    #[test]
    fn test_mcp_servers_from_acp_drops_empty_name() {
        for name in ["", "   ", "\t"] {
            let specs = mcp_servers_from_acp(vec![stdio_server(name, "/cmd")]);
            assert!(
                specs.is_empty(),
                "empty/whitespace name {name:?} must be dropped, got {specs:?}"
            );
        }
        // A valid server after a dropped-empty one still forwards.
        let specs =
            mcp_servers_from_acp(vec![stdio_server("", "/cmd"), stdio_server("good", "/cmd")]);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].id, "good");
    }

    // ── duplicate / colliding ids: first wins, rest dropped ─────────────

    /// Two names that collapse to the same id (a literal duplicate, or names
    /// that normalize together like "a b" and "a_b") must not both become specs
    /// — that would mint two MCP clients with identical ids and make tool
    /// dispatch nondeterministic. The first is kept; later collisions are
    /// dropped with a warn.
    #[test]
    fn test_mcp_servers_from_acp_dedups_colliding_ids() {
        let specs = mcp_servers_from_acp(vec![
            stdio_server("alpha beta", "/cmd"),
            stdio_server("alpha_beta", "/cmd"), // collapses to the same id
            stdio_server("gamma", "/cmd"),
            stdio_server("gamma", "/cmd"), // literal duplicate
        ]);
        assert_eq!(
            specs.len(),
            2,
            "colliding/duplicate ids must be deduped, got {specs:?}"
        );
        assert_eq!(specs[0].id, "alpha_beta");
        assert_eq!(specs[1].id, "gamma");
    }
    // ── ACP "follow" feature: ToolCall carries ToolCallLocation ─────────

    use super::{message_to_replay_updates, stream_chunk_to_session_update};
    use crate::domain::models::{
        ChatMessage, ContentBlockType, MessageRole, StreamChunk, ToolCallInfo,
    };
    use std::path::Path;

    fn replay_text(message: &ChatMessage) -> Vec<String> {
        message_to_replay_updates(message, Path::new("/repo"))
            .into_iter()
            .map(|update| {
                let acp::SessionUpdate::AgentMessageChunk(chunk) = update else {
                    panic!("expected agent chunk");
                };
                let acp::ContentBlock::Text(text) = chunk.content else {
                    panic!("expected text");
                };
                text.text
            })
            .collect()
    }

    fn notice(text: &str, after_text_bytes: usize) -> ContentBlockType {
        ContentBlockType::AcpNotice {
            text: text.into(),
            after_text_bytes,
        }
    }

    #[test]
    fn replay_notices_interleave_at_unicode_boundaries_and_equal_offsets() {
        let message = ChatMessage {
            role: MessageRole::Assistant,
            content: "Aé中B".into(),
            content_blocks: vec![
                notice("before", 0),
                notice("warning", 3),
                notice("error", 3),
                notice("trailing", 7),
            ],
            ..Default::default()
        };
        assert_eq!(
            replay_text(&message),
            ["before", "Aé", "warning", "error", "中B", "trailing"]
        );
        let notice_only = ChatMessage {
            role: MessageRole::Assistant,
            content_blocks: vec![notice("only", 0)],
            ..Default::default()
        };
        assert_eq!(replay_text(&notice_only), ["only"]);
    }

    #[test]
    fn replay_invalid_notice_offsets_fall_back_without_losing_text() {
        for offsets in [[3, 1], [2, 3], [0, 8]] {
            let message = ChatMessage {
                role: MessageRole::Assistant,
                content: "Aé中B".into(),
                content_blocks: vec![notice("first", offsets[0]), notice("second", offsets[1])],
                ..Default::default()
            };
            assert_eq!(replay_text(&message), ["Aé中B", "first", "second"]);
        }
    }

    #[test]
    fn replay_unmarked_warning_prose_is_unchanged() {
        let message = ChatMessage {
            role: MessageRole::Assistant,
            content: "Warning: provider-authored prose".into(),
            ..Default::default()
        };
        assert_eq!(replay_text(&message), ["Warning: provider-authored prose"]);
    }
    /// A `read` tool call emits a `ToolCall` whose `locations` point Zed's
    /// "follow" feature at the file, with a relative path resolved against the
    /// session `cwd`. Red-on-mutant: dropping the `.locations(...)` call in
    /// `stream_chunk_to_session_update` reddens the `len()` assertion.
    #[test]
    fn read_tool_use_emits_tool_call_with_cwd_resolved_location() {
        let chunk = StreamChunk::ToolUse {
            id: "tc-1".into(),
            name: "read".into(),
            input: serde_json::json!({ "file_path": "src/lib.rs" }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo"))
            .expect("read ToolUse must map to a ToolCall");
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall, got {update:?}");
        };
        assert_eq!(
            call.locations.len(),
            1,
            "a read must advertise exactly one follow location"
        );
        assert_eq!(
            call.locations[0].path,
            std::path::PathBuf::from("/repo/src/lib.rs"),
            "relative file_path must be resolved against cwd"
        );
        assert!(
            call.locations[0].line.is_none(),
            "no line hint is available for a plain read"
        );
        assert_eq!(
            call.kind,
            acp::ToolKind::Read,
            "a read must advertise kind=Read so Zed treats it as a file-open follow"
        );
    }

    /// Absolute paths pass through verbatim (never re-anchored to cwd); the
    /// tool name match is case-insensitive (`Read` == `read`).
    #[test]
    fn read_tool_use_keeps_absolute_path_verbatim() {
        let chunk = StreamChunk::ToolUse {
            id: "tc-2".into(),
            name: "Read".into(),
            input: serde_json::json!({ "file_path": "/etc/hostname" }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo")).unwrap();
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall");
        };
        assert_eq!(
            call.locations[0].path,
            std::path::PathBuf::from("/etc/hostname")
        );
    }

    /// A non-file tool (`bash`) advertises NO location — never point the editor
    /// at a guessed file. Guards against a mutant that attaches a bogus path to
    /// every tool call.
    #[test]
    fn non_file_tool_emits_no_location() {
        let chunk = StreamChunk::ToolUse {
            id: "tc-3".into(),
            name: "bash".into(),
            input: serde_json::json!({ "command": "ls -la" }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo")).unwrap();
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall");
        };
        assert!(
            call.locations.is_empty(),
            "bash must not advertise a follow location"
        );
        assert_eq!(
            call.kind,
            acp::ToolKind::Other,
            "a non-file tool must carry no kind (the unset default), so Zed does \
             not render it as a file-open or inline-edit follow"
        );
    }

    // ── Story 14-11 Task 2 — `edit` surfaces as an Edit-kind hunk Diff ────
    //
    // The Diff is built from the input at ToolUse time (old_string/new_string
    // are already present — no execution needed), mirroring codex-acp's shape.
    // These are RED today: `stream_chunk_to_session_update` never sets `.kind`
    // (defaults to `Other`) nor `.content` (empty), so the kind/Diff assertions
    // fail until Task 2 lands.

    /// An `edit` (search-and-replace) tool call surfaces as an Edit-kind
    /// `ToolCall` carrying exactly ONE hunk `Diff` whose path/old_text/new_text
    /// mirror the input, plus exactly one cwd-resolved follow location. This is
    /// the codex-parity surface Zed matches to follow + render the edited region.
    ///
    /// Red-on-mutant: drop `.kind(Edit)` → `Other` RED; drop `.content([Diff])`
    /// → `len()==0` RED; swap old/new → field-equalities RED; mis-resolve path →
    /// path/location assertions RED.
    #[test]
    fn edit_tool_use_emits_edit_kind_with_hunk_diff() {
        let chunk = StreamChunk::ToolUse {
            id: "tc-edit".into(),
            name: "edit".into(),
            input: serde_json::json!({
                "file_path": "src/lib.rs",
                "old_string": "fn old() {}",
                "new_string": "fn new() {}",
            }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo"))
            .expect("an edit ToolUse must map to a ToolCall");
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall, got {update:?}");
        };

        // kind = Edit (the Zed rendering discriminant for an inline buffer diff).
        assert_eq!(
            call.kind,
            acp::ToolKind::Edit,
            "an edit must advertise kind=Edit so Zed renders an inline buffer diff"
        );

        // Exactly one follow location; relative path resolved against cwd.
        assert_eq!(
            call.locations.len(),
            1,
            "an edit advertises exactly one follow location (its file)"
        );
        let resolved = std::path::PathBuf::from("/repo/src/lib.rs");
        assert_eq!(
            call.locations[0].path, resolved,
            "the relative file_path is resolved against cwd"
        );

        // Exactly ONE hunk Diff, hunk-scoped (not whole-file): path/old_text/
        // new_text mirror the input directly.
        assert_eq!(
            call.content.len(),
            1,
            "an edit carries exactly one hunk Diff"
        );
        let diff = match &call.content[0] {
            acp::ToolCallContent::Diff(d) => d,
            other => panic!("expected ToolCallContent::Diff, got {other:?}"),
        };
        assert_eq!(
            diff.path, resolved,
            "Diff path is the cwd-resolved file path (same target as the location)"
        );
        assert_eq!(
            diff.old_text.as_deref(),
            Some("fn old() {}"),
            "Diff.old_text is the input old_string (hunk-scoped, not whole-file)"
        );
        assert_eq!(
            diff.new_text.as_str(),
            "fn new() {}",
            "Diff.new_text is the input new_string"
        );
    }

    /// The canonical capitalized `Edit` surfaces identically to the lowercase
    /// `edit` alias: same Edit kind, one location, one hunk Diff mirroring the
    /// input. An absolute file_path passes through verbatim (never re-anchored).
    /// Guards against a mapper that classifies only one spelling.
    #[test]
    fn edit_tool_use_canonical_capitalized_alias_surfaces_identically() {
        let chunk = StreamChunk::ToolUse {
            id: "tc-edit-cap".into(),
            name: "Edit".into(),
            input: serde_json::json!({
                "file_path": "/abs/Cargo.toml",
                "old_string": "name = \"old\"",
                "new_string": "name = \"new\"",
            }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo"))
            .expect("capitalized Edit ToolUse must map to a ToolCall");
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall, got {update:?}");
        };

        assert_eq!(
            call.kind,
            acp::ToolKind::Edit,
            "the capitalized Edit alias must also be kind=Edit"
        );
        assert_eq!(call.locations.len(), 1);
        assert_eq!(
            call.locations[0].path,
            std::path::PathBuf::from("/abs/Cargo.toml"),
            "an absolute file_path passes through verbatim"
        );
        assert_eq!(
            call.content.len(),
            1,
            "the Edit alias carries one hunk Diff"
        );
        let diff = match &call.content[0] {
            acp::ToolCallContent::Diff(d) => d,
            other => panic!("expected Diff, got {other:?}"),
        };
        assert_eq!(diff.path, std::path::PathBuf::from("/abs/Cargo.toml"));
        assert_eq!(diff.old_text.as_deref(), Some("name = \"old\""));
        assert_eq!(diff.new_text.as_str(), "name = \"new\"");
    }

    /// A persisted read tool call is replayed with its location on
    /// `session/load`, so a reconnecting Zed client can still follow prior turns.
    #[test]
    fn replay_emits_completed_tool_call_with_location() {
        let message = ChatMessage {
            role: MessageRole::Assistant,
            tool_calls: vec![ToolCallInfo {
                id: "tc-replay".into(),
                name: "read".into(),
                input: serde_json::json!({ "file_path": "a/b.rs" }),
                result: None,
                started_at_ms: None,
                completed_at_ms: None,
                status: None,
                provider_id: None,
            }],
            retracted_at_ms: None,
            ..Default::default()
        };
        let updates = message_to_replay_updates(&message, Path::new("/repo"));
        let tool_calls: Vec<_> = updates
            .into_iter()
            .filter_map(|u| match u {
                acp::SessionUpdate::ToolCall(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(
            tool_calls[0].status,
            acp::ToolCallStatus::Completed,
            "replayed tool calls are already complete"
        );
        assert_eq!(
            tool_calls[0].locations[0].path,
            std::path::PathBuf::from("/repo/a/b.rs"),
            "replay must carry the follow location"
        );
    }

    // ── Story 14-11 Task 4 — `apply_patch` surfaces as multi-hunk Diffs ───
    //
    // The mapper parses the input `patch` at ToolUse time into one
    // `ToolCallContent::Diff` per hunk + one `ToolCallLocation` per file,
    // `kind = Edit` (codex-parity). RED today: `edit_tool_call_content`
    // returns an empty Vec for `apply_patch` (it only handles `edit`), and
    // `tool_call_locations` reads a top-level `file_path` (apply_patch carries
    // `patch` — paths live inside it), so both the Diff-content and the
    // multi-location assertions fail. `kind=Edit` for apply_patch is already
    // wired in `tool_call_kind`, so that assertion passes and guards it.

    /// A valid `apply_patch` with ONE Update File hunk + ONE Add File hunk
    /// surfaces as a single Edit-kind `ToolCall` with exactly TWO locations
    /// (one per file, cwd-resolved) and TWO `ToolCallContent::Diff` entries:
    /// the Update hunk hunk-scoped old/new text, the Add hunk new-text-only.
    #[test]
    fn apply_patch_tool_use_emits_edit_kind_with_one_diff_per_hunk() {
        let patch = "*** Begin Patch\n*** Update File: src/existing.rs\n@@\n-old fn\n+new fn\n*** Add File: src/created.rs\n+fresh line\n*** End Patch\n";
        let chunk = StreamChunk::ToolUse {
            id: "tc-patch".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({ "patch": patch }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo"))
            .expect("an apply_patch ToolUse must map to a ToolCall");
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall, got {update:?}");
        };

        assert_eq!(
            call.kind,
            acp::ToolKind::Edit,
            "apply_patch must advertise kind=Edit so Zed renders inline buffer diffs"
        );

        // One follow location per file touched, cwd-resolved, in patch order.
        assert_eq!(call.locations.len(), 2, "one location per file");
        assert_eq!(
            call.locations[0].path,
            std::path::PathBuf::from("/repo/src/existing.rs"),
            "the Update hunk's relative path resolves against cwd"
        );
        assert_eq!(
            call.locations[1].path,
            std::path::PathBuf::from("/repo/src/created.rs"),
            "the Add hunk's relative path resolves against cwd"
        );

        // One Diff per hunk, in patch order.
        assert_eq!(call.content.len(), 2, "one hunk Diff per file");

        // Hunk 1 — Update File: hunk-scoped old/new text.
        let update_diff = match &call.content[0] {
            acp::ToolCallContent::Diff(d) => d,
            other => panic!("content[0] must be a Diff, got {other:?}"),
        };
        assert_eq!(
            update_diff.path,
            std::path::PathBuf::from("/repo/src/existing.rs")
        );
        assert_eq!(
            update_diff.old_text.as_deref(),
            Some("old fn"),
            "Update hunk old_text is the joined `-` lines (hunk-scoped)"
        );
        assert_eq!(update_diff.new_text.as_str(), "new fn");

        // Hunk 2 — Add File: new content only, no old_text.
        let add_diff = match &call.content[1] {
            acp::ToolCallContent::Diff(d) => d,
            other => panic!("content[1] must be a Diff, got {other:?}"),
        };
        assert_eq!(
            add_diff.path,
            std::path::PathBuf::from("/repo/src/created.rs")
        );
        assert_eq!(
            add_diff.old_text, None,
            "an Add File hunk has no prior content — old_text must be absent"
        );
        assert_eq!(add_diff.new_text.as_str(), "fresh line");
    }

    /// A MALFORMED `apply_patch` (no `*** End Patch` terminator) must NOT be
    /// dropped: the `ToolCall` is still emitted with `kind=Edit`, and content
    /// falls back to raw text rather than the empty Vec a parse failure leaves.
    #[test]
    fn apply_patch_malformed_preserves_tool_call_with_text_fallback() {
        let malformed = "*** Begin Patch\n*** Update File: src/existing.rs\n@@\n-old fn\n+new fn\n";
        let chunk = StreamChunk::ToolUse {
            id: "tc-patch-bad".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({ "patch": malformed }),
        };
        let update = stream_chunk_to_session_update(&chunk, Path::new("/repo"))
            .expect("a malformed apply_patch must still emit a ToolCall");
        let acp::SessionUpdate::ToolCall(call) = update else {
            panic!("expected ToolCall, got {update:?}");
        };

        assert_eq!(
            call.kind,
            acp::ToolKind::Edit,
            "kind=Edit is independent of parse success"
        );
        assert!(
            !call.content.is_empty(),
            "a malformed patch must fall back to raw text content, not an empty Vec that \
             drops the edit from the client's view"
        );
        assert!(
            !matches!(&call.content[0], acp::ToolCallContent::Diff(_)),
            "the parse-failure fallback is raw text, not a spurious half-parsed Diff"
        );
    }

    /// The kind of a session update, with adjacent runs of the same text kind joined.
    fn kinds(updates: Vec<acp::SessionUpdate>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for update in updates {
            let text_of = |chunk: acp::ContentChunk| match chunk.content {
                acp::ContentBlock::Text(text) => text.text,
                _ => panic!("expected text"),
            };
            let (kind, body) = match update {
                acp::SessionUpdate::AgentThoughtChunk(chunk) => ("thought", text_of(chunk)),
                acp::SessionUpdate::AgentMessageChunk(chunk) => ("message", text_of(chunk)),
                acp::SessionUpdate::ToolCall(call) => ("call", call.tool_call_id.to_string()),
                acp::SessionUpdate::ToolCallUpdate(update) => {
                    ("result", update.tool_call_id.to_string())
                }
                other => panic!("unexpected {other:?}"),
            };
            match out.last_mut() {
                Some(last) if kind != "call" && kind != "result" && last.starts_with(kind) => {
                    last.push_str(&body)
                }
                _ => out.push(format!("{kind}:{body}")),
            }
        }
        out
    }

    /// One stored provider response, built the way `run_prompt` builds it.
    fn stored_response(chunks: &[StreamChunk], calls: Vec<ToolCallInfo>) -> ChatMessage {
        let mut span = crate::domain::models::ResponseSpanBuilder::default();
        let mut content = String::new();
        for chunk in chunks {
            match chunk {
                StreamChunk::Text { content: text, .. } => {
                    content.push_str(text);
                    span.text(text);
                }
                StreamChunk::Thinking { content: text, .. } => span.reasoning(text),
                StreamChunk::ToolUse { .. } => span.call(),
                _ => {}
            }
        }
        let span = span.finish();
        let mut blocks = vec![];
        if let Some(reasoning) = &span.reasoning {
            blocks.push(ContentBlockType::Thinking(reasoning.clone()));
        }
        blocks.push(ContentBlockType::ResponseSpan(span));
        ChatMessage {
            role: MessageRole::Assistant,
            content,
            content_blocks: blocks,
            tool_calls: calls,
            ..Default::default()
        }
    }

    fn call_info(id: &str, result: Option<(&str, bool)>) -> ToolCallInfo {
        ToolCallInfo {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({ "file_path": "a.rs" }),
            result: result.map(
                |(content, is_error)| crate::domain::models::ToolResultInfo {
                    content: content.into(),
                    is_error,
                    diff: Default::default(),
                    images: vec![],
                },
            ),
            started_at_ms: None,
            completed_at_ms: None,
            status: None,
            provider_id: None,
        }
    }

    /// Story 22.0c AC4/AC6 keystone: `session/load` replays the response as the live
    /// stream sent it — thoughts as `agent_thought_chunk` at their positions between
    /// message text and tool calls, with each tool call's result.
    #[test]
    fn story22_0c_load_replays_thoughts_at_their_positions_with_results() {
        let thinking = |content: &str| StreamChunk::Thinking {
            content: content.into(),
            parent_tool_use_id: None,
        };
        let text = |content: &str| StreamChunk::Text {
            content: content.into(),
            parent_tool_use_id: None,
        };
        let tool = |id: &str| StreamChunk::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({ "file_path": "a.rs" }),
        };
        let chunks = [
            thinking("A1"),
            thinking("A2"),
            text("X"),
            thinking("B"),
            tool("t1"),
            tool("t2"),
            text("Y"),
        ];
        let message = stored_response(
            &chunks,
            vec![
                call_info("t1", Some(("one", false))),
                call_info("t2", Some(("boom", true))),
            ],
        );
        let cwd = Path::new("/repo");
        let live = kinds(
            chunks
                .iter()
                .filter_map(|chunk| stream_chunk_to_session_update(chunk, cwd))
                .collect(),
        );
        let loaded = kinds(message_to_replay_updates(&message, cwd));
        assert_eq!(
            loaded,
            [
                "thought:A1A2",
                "message:X",
                "thought:B",
                "call:t1",
                "result:t1",
                "call:t2",
                "result:t2",
                "message:Y",
            ]
        );
        // The live stream has no results yet in this fixture: strip them and the
        // two agree on every thought, message and call position.
        let without_results: Vec<_> = loaded
            .iter()
            .filter(|kind| !kind.starts_with("result"))
            .cloned()
            .collect();
        assert_eq!(live, without_results);
        // Failed results replay as failed, successes as completed.
        let statuses: Vec<_> = message_to_replay_updates(&message, cwd)
            .into_iter()
            .filter_map(|update| match update {
                acp::SessionUpdate::ToolCallUpdate(update) => update.fields.status,
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            [acp::ToolCallStatus::Completed, acp::ToolCallStatus::Failed]
        );
    }

    /// A row recorded before the order was kept replays flat, as before, and
    /// notices keep their place against the answer text in an ordered row.
    #[test]
    fn story22_0c_load_keeps_flat_rows_and_places_notices_in_ordered_rows() {
        let mut flat = ChatMessage {
            role: MessageRole::Assistant,
            content: "answer".into(),
            content_blocks: vec![ContentBlockType::Thinking("hidden".into())],
            ..Default::default()
        };
        assert_eq!(
            kinds(message_to_replay_updates(&flat, Path::new("/repo"))),
            ["message:answer"],
            "no order retained: the old replay, which never invented a position"
        );
        flat.content_blocks.clear();

        let mut ordered = stored_response(
            &[
                StreamChunk::Thinking {
                    content: "why".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::Text {
                    content: "abcd".into(),
                    parent_tool_use_id: None,
                },
            ],
            vec![],
        );
        ordered.content_blocks.push(notice("warn", 2));
        assert_eq!(
            kinds(message_to_replay_updates(&ordered, Path::new("/repo"))),
            ["thought:why", "message:abwarncd"],
            "the notice splits the text where it was raised"
        );
        // An unusable offset falls back to the flat replay instead of guessing.
        ordered
            .content_blocks
            .retain(|b| !matches!(b, ContentBlockType::AcpNotice { .. }));
        ordered.content_blocks.push(notice("bad", 99));
        let updates = kinds(message_to_replay_updates(&ordered, Path::new("/repo")));
        assert_eq!(updates, ["message:abcdbad"]);
    }

    /// Story 22.5: the `thought_level` option lists the model's known levels with the session's
    /// choice current, and a model nobody knows gets the provisional levels marked unverified.
    #[test]
    fn story22_5_thought_level_lists_the_models_known_levels() {
        use crate::domain::models::reasoning::{
            CapabilitySource, Effort, EffortSet, Reasoning, ReasoningCapability, ReasoningFact,
            ReasoningSupport,
        };
        use crate::domain::services::turn_reasoning::test_support::provider;
        let config = crate::domain::models::AppConfig::default();
        let fact = ReasoningFact::new(
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts: EffortSet::of([Effort::Low, Effort::High]),
                default: None,
                can_disable: true,
                mechanism: None,
            }),
            CapabilitySource::Bundled,
        );
        let values = |option: &acp::SessionConfigOption| {
            let acp::SessionConfigKind::Select(select) = &option.kind else {
                panic!("a select");
            };
            let acp::SessionConfigSelectOptions::Ungrouped(options) = &select.options else {
                panic!("ungrouped");
            };
            (
                select.current_value.0.to_string(),
                options
                    .iter()
                    .map(|o| o.value.0.to_string())
                    .collect::<Vec<_>>(),
                options.iter().map(|o| o.name.clone()).collect::<Vec<_>>(),
            )
        };
        let known = provider("prov", "m", None, Some(fact));
        let option = super::thought_level_option(&config, &known, "m", Some(Reasoning::Off));
        assert_eq!(
            option.category,
            Some(acp::SessionConfigOptionCategory::ThoughtLevel)
        );
        assert_eq!(option.id.0.as_ref(), "thought_level");
        let (current, levels, _) = values(&option);
        assert_eq!(current, "off");
        assert_eq!(levels, ["default", "off", "low", "high"]);
        let unknown = provider("prov", "m", None, None);
        let (current, levels, names) =
            values(&super::thought_level_option(&config, &unknown, "m", None));
        assert_eq!(current, "default");
        assert_eq!(levels, ["default", "low", "medium", "high"]);
        assert!(
            names.iter().all(|name| name.ends_with("(unverified)")),
            "{names:?}"
        );
    }
}

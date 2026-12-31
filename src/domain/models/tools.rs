#![allow(dead_code)]
use serde::{Deserialize, Serialize};

/// Definition of a tool available to the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// Whether this tool may execute concurrently with other tools in the same batch.
    /// Defaults to `false` (sequential) for safety.  Future tools (e.g. Glob, Grep,
    /// WebFetch) must opt in explicitly.
    #[serde(default)]
    pub parallel_safe: bool,
}

/// Per-call execution identity supplied by the scheduler.
#[derive(Debug, Clone, Copy)]
pub struct ToolInvocation<'a> {
    pub conversation_id: &'a str,
    pub route: Option<super::turn::TurnRoute>,
    pub permission_resolution: Option<super::approval::PermissionResolution>,
    /// The agent-origin restriction this call was judged against (Story 19.29).
    /// Travels with the call so delegation never reads shared adapter state.
    pub agent_restriction: Option<&'a super::agent::AgentToolRestriction>,
    /// The skill-origin restriction this call was judged against.
    pub skill_restriction: Option<&'a super::skill_restriction::SkillToolRestriction>,
    /// Story Q-6 AC3: the originating turn's context-token count, the trusted
    /// input of the delegated-launch budget guard. Travels with THIS call; `0`
    /// is "no parent context", never another call's value.
    pub parent_ctx_tokens: u32,
    /// Story Q-6 AC3: the originating turn's trace, `None` when it has none.
    pub parent_trace: Option<&'a super::trace_context::TraceContext>,
    /// Story 22.5: the effort the originating turn requested (not its effective value), for a
    /// delegated child to resolve against its own model. `ModelDefault` when there is none.
    pub parent_effort: super::reasoning::Reasoning,
    /// What the host of the originating turn says about background work: the trusted
    /// description of a background-capable `task` call (built only by the host of a writable
    /// interactive tab) or that this host refuses it. `None` for a call no host described.
    pub background: Option<&'a crate::domain::ports::BackgroundHost>,
    /// The plan file the model of this call's turn was told to write (Plan mode). `None` when
    /// the turn was given none, as for a subagent: never another tab's or the host's current one.
    pub plan_file: Option<&'a std::path::Path>,
}

/// The trusted per-call context a turn hands the scheduler for the calls of one
/// batch (Story Q-6 AC3). Immutable and owned by the call: nothing shares it
/// across turns, and a call without one runs with [`Default`] — no parent
/// context and no trace.
#[derive(Debug, Clone, Default)]
pub struct TaskCallContext {
    pub parent_ctx_tokens: u32,
    pub parent_trace: Option<super::trace_context::TraceContext>,
    pub parent_effort: super::reasoning::Reasoning,
    /// The parent task's work record (Story 24.3): a settled delegated child is linked in it.
    pub work: Option<std::sync::Arc<dyn crate::domain::ports::WorkEvents>>,
    /// The host's statement about background work for this batch (see [`ToolInvocation::background`]).
    pub background: Option<crate::domain::ports::BackgroundHost>,
    /// The turn is the wake of the operator's own background task and nothing foreign has
    /// entered it or its lineage: its approvals keep the operator's standing grants. Read only
    /// together with an own-wake approval source.
    pub operators_own_wake: bool,
    /// A room's turn is tainted by something besides the room's own text: its context before
    /// the turn, or material that entered it since. Read only with a room approval source.
    pub taint_apart_from_route: bool,
    /// No standing grant answers this batch, though nothing taints it: its history holds a row
    /// another surface wrote (a channel sender's text in the daemon's one conversation). Hooks
    /// and the turn's other rules run as for any operator turn.
    pub bar_standing_grants: bool,
    /// The plan file the turn's model was told to write (see [`ToolInvocation::plan_file`]).
    pub plan_file: Option<std::path::PathBuf>,
}

/// Tracking info for an in-progress or completed tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallInfo {
    pub id: String,
    pub name: String,
    /// Story 19.20c `A6`: may be absent on a withheld attach projection.
    #[serde(default)]
    pub input: serde_json::Value,
    pub result: Option<ToolResultInfo>,
    /// Unix timestamp in milliseconds (architecture spec uses Instant, but Instant is not serializable).
    pub started_at_ms: Option<u64>,
    /// Unix timestamp in milliseconds.
    pub completed_at_ms: Option<u64>,
    /// Optional status chip string (e.g. "● Executing") set by the event loop
    /// when a `ToolCallTransition` is received.  Omitted from serialisation when
    /// unset so old session JSONL loads cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The call id the provider emitted (Story 20.1d4a T2), kept when the UI
    /// renames `id`; the provider history uses it in place of `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

impl ToolCallInfo {
    /// The id the provider knows this call by.
    pub fn wire_id(&self) -> &str {
        self.provider_id.as_deref().unwrap_or(&self.id)
    }
}

/// Result of a tool execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
    /// Images the tool returned beside `content` (Story 20.1d4a T1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<super::message::ImageAttachment>,
}

/// Info about a tool result stored in ToolCallInfo.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultInfo {
    pub content: String,
    pub is_error: bool,
    /// Result images, persisted for the provider history (Story 20.1d4a T1);
    /// every outward transcript projection empties them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<super::message::ImageAttachment>,
    /// UI-only display-diff state for completed Write calls (Story 19.1,
    /// FR30). See [`WriteDiffState`] for why this is an enum rather than an
    /// `Option<Vec<DiffLine>>` — the Option encoding made the widget state
    /// things that were false, which ruling A4 forbids.
    ///
    /// Persisted with the conversation, so `#[serde(default)]` is mandatory
    /// for old session JSONL; the default is deliberately
    /// `NotCaptured { HistoricalOrReattached }` and never `NewFile`.
    /// NEVER mirrored onto the provider-facing [`ToolResult`] (A5 — the
    /// model's bytes are unchanged).
    #[serde(default)]
    pub diff: super::diff::WriteDiffState,
}

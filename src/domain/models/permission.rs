#![allow(dead_code)]
use serde::{Deserialize, Serialize};

/// Permission mode governing tool execution approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[repr(u8)]
pub enum PermissionMode {
    /// Every tool call requires explicit approval (except Safe tools).
    Normal = 0,
    /// All tool calls auto-approved (dangerous) — blocklist still enforced.
    Yolo = 1,
    /// Plan mode: read-only tools auto-allowed; Standard/Elevated blocked without prompt.
    Plan = 2,
    /// Read + Write/Edit auto-allowed; Elevated tools still prompt.
    AutoEdit = 3,
}

/// Risk category for tool classification (AC1, AC7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolRisk {
    /// Cannot modify state — Read, Glob, Grep.
    Safe,
    /// Modify files in workspace — Write, Edit.
    Standard,
    /// Arbitrary execution / network egress — Bash, WebFetch.
    Elevated,
    /// Dangerous command patterns matched by blocklist (always overrides mode).
    Blocked,
}

/// The read-only live-session listing tool a daemon registers only when launched
/// with `RUSTAIN_LOCAL_SESSIONS=1` (Story 27.1).
pub const LIST_SESSIONS_TOOL_NAME: &str = "list_sessions";

/// The tool that sends a message to another live session of this account. A daemon
/// registers it only when launched with `RUSTAIN_LOCAL_SESSIONS=1` (Story 27.1).
pub const SEND_SESSION_MESSAGE_TOOL_NAME: &str = "send_session_message";

/// The tool with which a room's agent speaks in its shared room (Story 28.2). A daemon
/// registers it only once it holds rooms.
pub const ROOM_TOOL_NAME: &str = "room_say";

/// The tool with which a room's agent works on the room's items (Story 28.3): post, take,
/// contribute, read. Registered like [`ROOM_TOOL_NAME`], only once a daemon holds rooms.
pub const WORK_TOOL_NAME: &str = "room_work";

/// Map a built-in tool name to its risk category (AC1).
/// Unknown tools (including MCP/skill tools sharing names with builtins in different case)
/// default to `Elevated` (fail-safe) — matching is exact on the canonical capitalized builtin IDs.
pub fn risk_for_builtin(tool_name: &str) -> ToolRisk {
    match tool_name {
        "Read" | "Glob" | "Grep" | "activate_skill" | "exit_plan_mode" | "propose_plan"
        | "remember" | "remember_fact" => ToolRisk::Safe,
        // Serves only this session's own stored output; the store derives the principal.
        super::tool_output::READ_TOOL_NAME => ToolRisk::Safe,
        // Raising has no recipient I/O. Safe never authorizes sending; the
        // operator's explicit proposal decision remains the only send boundary.
        "propose_team_message" => ToolRisk::Safe,
        // Reads only the account's own live-session directory (opaque selector and
        // busy/idle); it sends, wakes and discloses nothing else.
        LIST_SESSIONS_TOOL_NAME => ToolRisk::Safe,
        // A message to another session is an outward act and can spend that session's
        // turn: the class of `converse_with_peer`, named here so that no later default
        // can move it. A standing grant is by tool name, so one for another tool never
        // covers it, and a turn holding peer text meets the same taint rule.
        SEND_SESSION_MESSAGE_TOOL_NAME => ToolRisk::Elevated,
        // A message to the whole room is an outward act that can spend other members'
        // turns: the class of `converse_with_peer`. A turn holding room text meets the same
        // taint rule, and a standing grant is by tool name.
        // Every action of the work tool is an outward act or reads what another member wrote:
        // the class of `room_say`, named so that no later default can move it.
        ROOM_TOOL_NAME | WORK_TOOL_NAME => ToolRisk::Elevated,
        "Write" | "Edit" | "edit" | "apply_patch" => ToolRisk::Standard,
        "Bash" | "WebFetch" => ToolRisk::Elevated,
        _ => ToolRisk::Elevated,
    }
}

/// Type of filesystem operation being requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOperation {
    Read,
    Write,
}

/// Classification of a file path relative to workspace boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccessType {
    Workspace,
    External,
    Export,
}

/// Outcome of the PlanApprovalCard widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanApprovalOutcome {
    ApproveNormal,
    ApproveAutoEdit,
    Reject,
    Revise,
}

/// Provenance of a file path included in conversation context.
/// Distinguishes user-supplied paths (CLI `--file`, TUI `@mention`) from paths
/// suggested by the model via a tool call, so workspace gating can key on who
/// named the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileContextProvenance {
    /// Path was provided by the user; workspace boundary checks are skipped
    /// for reads, but blocklist/traversal checks still apply.
    #[default]
    UserProvided,
    /// Path was supplied by a remote/cross-process peer. Session-root
    /// validation must fail closed; it never inherits user-provided read
    /// exemptions.
    RemoteProvided,
    /// Path was suggested by the model (e.g. a Read tool argument); subject to
    /// workspace boundary checks.
    ModelSuggested,
}

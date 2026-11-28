//! Durable MCP task models and conversions from rmcp's typed task protocol.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical lifecycle status shared with rmcp.
pub use rmcp::model::TaskStatus;

/// `resultType` discriminator on a `tools/call` reply that created a task (R-13).
pub const RESULT_TYPE_TASK: &str = "task";

/// `resultType` discriminator on a `tasks/get`/`tasks/cancel` reply (the RC's
/// value for a settled response; a `tasks/cancel` ack is `{"resultType":"complete"}`).
pub const RESULT_TYPE_COMPLETE: &str = "complete";

/// Flat task record shared by the creation reply and every `tasks/get` reply.
///
/// Captured shape (create + get): `taskId`, `status`, `createdAt`,
/// `lastUpdatedAt`, `ttlMs`, `pollIntervalMs`, optional `statusMessage`.
/// The RC flattens these at the top level (no nested `task` object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTask {
    /// Server-chosen task identifier — untrusted input, sanitize before use.
    pub task_id: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// RFC3339 timestamp (captured as a string; never parsed to a clock type).
    pub created_at: String,
    pub last_updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

/// Convert an SDK task handle without serializing its fields.
pub fn from_sdk_task(task: rmcp::model::Task) -> McpTask {
    McpTask {
        task_id: task.task_id,
        status: task.status,
        status_message: task.status_message,
        created_at: task.created_at,
        last_updated_at: task.last_updated_at,
        ttl_ms: task.ttl_ms,
        poll_interval_ms: task.poll_interval_ms,
    }
}

/// Reply to a task-creating `tools/call` (captured: `resultType: "task"` +
/// flat task fields).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskReply {
    pub result_type: String,
    #[serde(flatten)]
    pub task: McpTask,
}

impl CreateTaskReply {
    /// R-13 detection rule: a `tools/call` reply is a task iff
    /// `resultType == "task"`. Anything else is a normal tool result.
    pub fn is_task(&self) -> bool {
        self.result_type == RESULT_TYPE_TASK
    }
}

/// Reply to `tasks/get` (captured: `resultType: "complete"` + flat task
/// fields + inlined terminal payloads).
///
/// `requestState` appears on this server's responses (spike drift D1) and is
/// deliberately NOT modeled — it is response-side noise; correlation is
/// taskId + input-request key. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGetReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
    #[serde(flatten)]
    pub task: McpTask,
    /// Inlined tool result when `status == "completed"` (CallToolResult shape,
    /// including `isError: true` for tool-level failures — R-14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Inlined structured error when `status == "failed"` (JSON-RPC-error-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
    /// Outstanding input requests when `status == "input_required"`.
    /// Keys are unique over the task lifetime. The driver correlates an
    /// answer by key (R-6) and resumes via `tasks/update` — never a replayed
    /// `tools/call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_requests: Option<BTreeMap<String, InputRequest>>,
}

/// Structured error inlined on a `failed` task (captured: `{code, message}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// One outstanding input request envelope (captured: `{method, params}`
/// where params carries an opaque request body such as `elicitation/create`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputRequest {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// The operator's answer to one outstanding [`InputRequest`] (captured:
/// `{action, content?}` where action is `"accept" | "decline" | "cancel"`).
/// `decline`/`cancel` are forwarded verbatim, never locally mapped (R-10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputResponse {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
}

/// Ack reply for `tasks/cancel` (and, in 17.5b, `tasks/update`).
/// Captured as `{"resultType": "complete"}` — an empty payload we decode
/// tolerantly (drift D2: the README's "empty {}" claim is wrong on the wire).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskAck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
}

impl TaskAck {
    /// Only an explicit complete result may authorize cancellation.
    pub fn is_complete(&self) -> bool {
        self.result_type.as_deref() == Some(RESULT_TYPE_COMPLETE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/mcp/{name}", env!("CARGO_MANIFEST_DIR"));
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fixture {path}: {e}"));
        let envelope: Value = serde_json::from_str(&raw).expect("envelope parses");
        envelope
            .get("result")
            .cloned()
            .expect("envelope has result")
    }

    #[test]
    fn captured_fixtures_match_the_manifest_sha256_provenance() {
        // Task 0b / Class-C: the wire types are pinned to the CAPTURED mcpkit
        // bytes. Verifying each fixture against its recorded sha256 kills the
        // "edit a fixture together with its codec expectation" mutant — a silent
        // fixture edit no longer stays green.
        use sha2::{Digest, Sha256};
        let dir = format!("{}/tests/fixtures/mcp", env!("CARGO_MANIFEST_DIR"));
        let manifest_raw = std::fs::read_to_string(format!("{dir}/manifest.json"))
            .expect("manifest.json is readable");
        let manifest: serde_json::Map<String, Value> =
            serde_json::from_str(&manifest_raw).expect("manifest parses");
        assert!(
            !manifest.is_empty(),
            "manifest must pin at least one captured fixture"
        );
        for (name, entry) in &manifest {
            let expected = entry
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("manifest entry {name} has no sha256"));
            let bytes = std::fs::read(format!("{dir}/{name}"))
                .unwrap_or_else(|e| panic!("fixture {name}: {e}"));
            let actual = hex::encode(Sha256::digest(&bytes));
            assert_eq!(
                actual, expected,
                "fixture {name} drifted from its captured sha256 — re-capture (Task 0b) \
                 or restore the bytes; never hand-edit a pinned capture"
            );
        }
    }

    #[test]
    fn create_task_fixture_decodes_flat_with_result_type() {
        let reply: CreateTaskReply =
            serde_json::from_value(fixture("create_task.json")).expect("decodes");
        assert!(reply.is_task());
        assert_eq!(reply.task.status, TaskStatus::Working);
        assert!(reply.task.task_id.starts_with("task-"));
        assert_eq!(reply.task.ttl_ms, Some(300_000));
        assert_eq!(reply.task.poll_interval_ms, Some(1_000));
        assert!(!reply.task.created_at.is_empty());
        assert!(!reply.task.last_updated_at.is_empty());
    }

    #[test]
    fn get_working_fixture_decodes() {
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_working.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::Working);
        assert!(reply.result.is_none());
        assert!(reply.error.is_none());
        assert!(reply.input_requests.is_none());
    }

    #[test]
    fn get_completed_fixture_decodes_with_inlined_result() {
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_completed.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::Completed);
        let result = reply.result.expect("completed inlines the tool result");
        assert!(result.get("content").is_some(), "CallToolResult shape");
    }

    #[test]
    fn get_input_required_fixture_decodes_keyed_input_requests() {
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_input_required.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::InputRequired);
        let requests = reply
            .input_requests
            .expect("input_required carries requests");
        let (key, req) = requests.iter().next().expect("at least one key");
        assert!(!key.is_empty(), "key is the lifetime-scoped correlation id");
        assert_eq!(req.method, "elicitation/create");
        assert!(req.params.get("requestedSchema").is_some());
    }

    #[test]
    fn cancel_ack_fixture_decodes_tolerantly() {
        let ack: TaskAck = serde_json::from_value(fixture("cancel_ack.json")).expect("decodes");
        assert_eq!(ack.result_type.as_deref(), Some("complete"));
    }

    #[test]
    fn get_cancelled_fixture_decodes_with_status_message() {
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_cancelled.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::Cancelled);
        assert!(reply.task.status_message.is_some());
    }

    #[test]
    fn get_failed_fixture_decodes_inlined_error() {
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_failed.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::Failed);
        let error = reply.error.expect("failed inlines a structured error");
        assert_eq!(error.code, -32603);
        assert!(!error.message.is_empty());
    }

    #[test]
    fn get_completed_iserror_fixture_decodes_tool_error_as_completed() {
        // R-14: isError:true is a COMPLETED task, never a Failed one.
        let reply: TaskGetReply =
            serde_json::from_value(fixture("get_completed_iserror.json")).expect("decodes");
        assert_eq!(reply.task.status, TaskStatus::Completed);
        let result = reply.result.expect("completed inlines the tool result");
        assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn input_response_serializes_action_only_when_content_is_absent() {
        // `decline`/`cancel` answers may carry no content (R-10); the field
        // must be omitted from the wire, not serialized as null.
        let response = InputResponse {
            action: "decline".to_string(),
            content: None,
        };
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({"action": "decline"})
        );
    }

    #[test]
    fn update_ack_fixture_decodes_tolerantly() {
        // R-1: `tasks/update` accepts BOTH `{}` and `{"resultType":"complete"}`
        // — the next `tasks/get` observes whether the task actually left
        // `input_required`, so over-tolerance here is self-correcting.
        let ack: TaskAck = serde_json::from_value(fixture("update_ack.json")).expect("decodes");
        assert_eq!(ack.result_type.as_deref(), Some("complete"));
        let empty: TaskAck = serde_json::from_value(serde_json::json!({})).expect("empty decodes");
        assert_eq!(empty.result_type, None);
    }
}

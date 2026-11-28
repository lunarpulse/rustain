//! Narrow task-lifecycle transport seam backed by rmcp's typed protocol.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::process::Stdio;
use std::sync::Arc;

use rmcp::model::{ClientJsonRpcMessage, JsonRpcMessage, RequestId, ServerJsonRpcMessage};
use rmcp::transport::{
    Transport,
    async_rw::{AsyncRwTransport, DEFAULT_MAX_LINE_LENGTH},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use rmcp::model::{
    CancelTaskParams, CancelTaskRequest, ClientRequest, GetTaskParams, GetTaskRequest,
    ServerResult, TaskPayload, UpdateTaskParams, UpdateTaskRequest,
};
use rmcp::service::{Peer, RoleClient, ServiceError};
use serde_json::Value;

use super::error::McpError;
use super::tasks::{InputRequest, InputResponse, TaskAck, TaskError, TaskGetReply, from_sdk_task};

const RAW_TASK_INPUTS: &str = "io.rustain/internal-task-inputs";
// Entries belong to this transport generation and are consumed by responses.
// A peer that never answers eventually fails closed rather than growing memory.
const MAX_PENDING_TASK_GETS: usize = 1024;

/// Stdio transport that checks the JSON-RPC result shape before rmcp decodes
/// its untagged result union. In rmcp 3.11.0 `EmptyObject` also deserializes
/// from an empty sequence, so checking the typed result is too late.
pub(crate) struct StrictStdioTransport {
    child: Child,
    transport: AsyncRwTransport<RoleClient, DuplexStream, ChildStdin>,
    input: JoinHandle<()>,
    pending: Arc<Mutex<HashSet<RequestId>>>,
}

impl StrictStdioTransport {
    pub(crate) fn new(mut command: Command) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing child stdout"))?;
        let (reader, mut writer) = tokio::io::duplex(8192);
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let input_pending = Arc::clone(&pending);
        let input = tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                let count = match (&mut stdout)
                    .take((DEFAULT_MAX_LINE_LENGTH + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await
                {
                    Ok(count) => count,
                    Err(_) => break,
                };
                if count == 0 || count > DEFAULT_MAX_LINE_LENGTH {
                    break;
                }
                if line.last() != Some(&b'\n') {
                    break;
                }
                let Ok(output) = process_input(&line, &input_pending).await else {
                    break;
                };
                if writer
                    .write_all(output.as_deref().unwrap_or(&line))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            transport: AsyncRwTransport::new(reader, stdin)
                .with_max_line_length(DEFAULT_MAX_LINE_LENGTH * 4 + 4096),
            input,
            pending,
        })
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }
}

// Reject non-object successful results before rmcp's result union can normalize
// their shape. Preserve raw keyed inputs only for a correlated tasks/get.
// Non-JSON and other unrelated envelopes still go to the SDK.
async fn process_input(
    line: &[u8],
    pending: &Mutex<HashSet<RequestId>>,
) -> Result<Option<Vec<u8>>, ()> {
    let source = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    let Ok(Value::Object(mut object)) = serde_json::from_slice(source) else {
        return Ok(None);
    };
    if object
        .get("result")
        .is_some_and(|result| !result.is_object())
    {
        return Err(());
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || object.contains_key("method")
        || (!object.contains_key("result") && !object.contains_key("error"))
    {
        return Ok(None);
    }
    let id = object
        .get("id")
        .and_then(|id| <RequestId as serde::Deserialize>::deserialize(id).ok());
    let expected = match id {
        Some(id) => pending.lock().await.remove(&id),
        None => false,
    };
    let Some(result) = object.get_mut("result").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    // Never trust or expose a peer-supplied copy of the internal carrier.
    let mut changed = result
        .get_mut("_meta")
        .and_then(Value::as_object_mut)
        .is_some_and(|meta| meta.remove(RAW_TASK_INPUTS).is_some());
    if expected && result.get("status").and_then(Value::as_str) == Some("input_required") {
        if let Some(inputs) = result
            .get_mut("inputRequests")
            .and_then(Value::as_object_mut)
        {
            let original = Value::Object(inputs.clone());
            for request in inputs.values_mut() {
                if request.get("method").and_then(Value::as_str) == Some("elicitation/create")
                    && let Some(schema) = request
                        .get_mut("params")
                        .and_then(|params| params.get_mut("requestedSchema"))
                    && schema.is_object()
                {
                    *schema = serde_json::json!({"type":"object","properties":{}});
                }
            }
            let meta = result
                .entry("_meta")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(RAW_TASK_INPUTS.into(), original);
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    let mut bytes = serde_json::to_vec(&object).map_err(|_| ())?;
    bytes.push(b'\n');
    Ok(Some(bytes))
}

impl Transport<RoleClient> for StrictStdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let id = match &item {
            JsonRpcMessage::Request(request)
                if matches!(&request.request, ClientRequest::GetTaskRequest(_)) =>
            {
                Some(request.id.clone())
            }
            _ => None,
        };
        let pending = Arc::clone(&self.pending);
        let send = self.transport.send(item);
        async move {
            if let Some(id) = &id {
                let mut requests = pending.lock().await;
                if requests.len() >= MAX_PENDING_TASK_GETS || !requests.insert(id.clone()) {
                    return Err(io::Error::other(
                        "task request registry capacity or ID conflict",
                    ));
                }
            }
            let result = send.await;
            if result.is_err()
                && let Some(id) = &id
            {
                pending.lock().await.remove(id);
            }
            result
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        self.transport.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.transport.close().await?;
        match tokio::time::timeout(std::time::Duration::from_secs(3), self.child.wait()).await {
            Ok(result) => {
                result?;
            }
            Err(_) => {
                self.child.kill().await?;
            }
        }
        self.input.abort();
        Ok(())
    }
}

impl Drop for StrictStdioTransport {
    fn drop(&mut self) {
        self.input.abort();
    }
}

/// The narrow task-lifecycle seam the MCP task driver polls through.
#[async_trait::async_trait]
pub trait McpTaskTransport: Send + Sync {
    async fn tasks_get(&self, task_id: &str) -> Result<TaskGetReply, McpError>;
    async fn tasks_cancel(&self, task_id: &str) -> Result<TaskAck, McpError>;
    async fn tasks_update(
        &self,
        task_id: &str,
        responses: BTreeMap<String, InputResponse>,
    ) -> Result<TaskAck, McpError>;
}

/// Production task transport over the live rmcp peer.
pub struct PeerTaskTransport {
    peer: Peer<RoleClient>,
}

impl PeerTaskTransport {
    pub fn new(peer: Peer<RoleClient>) -> Self {
        Self { peer }
    }

    async fn send(&self, method: &str, request: ClientRequest) -> Result<ServerResult, McpError> {
        self.peer
            .send_request(request)
            .await
            .map_err(|error| task_service_error(method, error))
    }
}

// Never render SDK errors: transport sources may contain authorization
// challenges, and JSON-RPC errors contain peer-controlled messages and data.
fn task_service_error(method: &str, error: ServiceError) -> McpError {
    match error {
        ServiceError::TransportClosed => {
            McpError::TransportClosed(format!("{method}: transport closed"))
        }
        ServiceError::TransportSend(_) => {
            McpError::TransportClosed(format!("{method}: transport send failed"))
        }
        ServiceError::McpError(error) => {
            McpError::TaskProtocol(format!("{method}: JSON-RPC error code {}", error.code.0))
        }
        ServiceError::UnexpectedResponse => {
            McpError::TaskProtocol(format!("{method}: unexpected response"))
        }
        ServiceError::SubscriptionLagged { .. } => {
            McpError::TaskProtocol(format!("{method}: subscription lagged"))
        }
        ServiceError::Cancelled { .. } => {
            McpError::TaskProtocol(format!("{method}: request cancelled"))
        }
        ServiceError::Timeout { .. } => {
            McpError::TaskProtocol(format!("{method}: request timeout"))
        }
        ServiceError::InputRequiredRoundsExceeded { .. } => {
            McpError::TaskProtocol(format!("{method}: input-required round limit exceeded"))
        }
        _ => McpError::TaskProtocol(format!("{method}: service error")),
    }
}

fn decode_ack(method: &str, result: ServerResult, allow_empty: bool) -> Result<TaskAck, McpError> {
    match result {
        ServerResult::TaskAckResult(ack) if ack.result_type.is_complete() => Ok(TaskAck {
            result_type: Some("complete".into()),
        }),
        ServerResult::EmptyResult(_) if allow_empty => Ok(TaskAck { result_type: None }),
        _ => Err(McpError::TaskProtocol(format!(
            "{method}: invalid acknowledgement"
        ))),
    }
}

fn decode_get(
    result: rmcp::model::GetTaskResult,
    require_original: bool,
) -> Result<TaskGetReply, McpError> {
    if !result.result_type.is_complete() {
        return Err(McpError::TaskProtocol(
            "tasks/get: invalid result type".into(),
        ));
    }
    let original = result
        .meta
        .and_then(|mut meta| meta.0.remove(RAW_TASK_INPUTS));
    let detailed = result.task;
    let mut reply = TaskGetReply {
        result_type: Some("complete".into()),
        task: from_sdk_task(detailed.task),
        result: None,
        error: None,
        input_requests: None,
    };
    match detailed.payload {
        TaskPayload::Working | TaskPayload::Cancelled => {}
        TaskPayload::Completed { result } => reply.result = Some(Value::Object(result)),
        TaskPayload::Failed { mut error } => {
            let code = error
                .remove("code")
                .and_then(|value| value.as_i64())
                .ok_or_else(|| McpError::TaskProtocol("tasks/get: invalid error code".into()))?;
            let Some(Value::String(message)) = error.remove("message") else {
                return Err(McpError::TaskProtocol(
                    "tasks/get: invalid error message".into(),
                ));
            };
            reply.error = Some(TaskError {
                code,
                message,
                data: error.remove("data").filter(|v| !v.is_null()),
            });
        }
        TaskPayload::InputRequired { input_requests } => {
            if let Some(original) = original {
                let requests = serde_json::from_value(original).map_err(|_| {
                    McpError::TaskProtocol("tasks/get: invalid input requests".into())
                })?;
                reply.input_requests = Some(requests);
                return Ok(reply);
            }
            if require_original {
                return Err(McpError::TaskProtocol(
                    "tasks/get: original input requests unavailable".into(),
                ));
            }
            let requests = input_requests
                .into_iter()
                .map(|(key, request)| {
                    // The SDK input request is a heterogeneous, opaque request union.
                    let value = serde_json::to_value(request).map_err(|_| {
                        McpError::TaskProtocol("tasks/get: invalid input request".into())
                    })?;
                    let Value::Object(mut object) = value else {
                        return Err(McpError::TaskProtocol(
                            "tasks/get: invalid input request".into(),
                        ));
                    };
                    let Some(Value::String(method)) = object.remove("method") else {
                        return Err(McpError::TaskProtocol(
                            "tasks/get: missing input method".into(),
                        ));
                    };
                    let request = InputRequest {
                        method,
                        params: object.remove("params").unwrap_or(Value::Null),
                    };
                    Ok((key, request))
                })
                .collect::<Result<_, McpError>>()?;
            reply.input_requests = Some(requests);
        }
        _ => {
            return Err(McpError::TaskProtocol(
                "tasks/get: unsupported task payload".into(),
            ));
        }
    }
    Ok(reply)
}

#[async_trait::async_trait]
impl McpTaskTransport for PeerTaskTransport {
    async fn tasks_get(&self, task_id: &str) -> Result<TaskGetReply, McpError> {
        let request = GetTaskRequest::new(GetTaskParams::new(task_id));
        match self
            .send("tasks/get", ClientRequest::GetTaskRequest(request))
            .await?
        {
            ServerResult::GetTaskResult(result) => decode_get(result, true),
            _ => Err(McpError::TaskProtocol(
                "tasks/get: unexpected result".into(),
            )),
        }
    }

    async fn tasks_cancel(&self, task_id: &str) -> Result<TaskAck, McpError> {
        let request = CancelTaskRequest::new(CancelTaskParams::new(task_id));
        let result = self
            .send("tasks/cancel", ClientRequest::CancelTaskRequest(request))
            .await?;
        decode_ack("tasks/cancel", result, false)
    }

    async fn tasks_update(
        &self,
        task_id: &str,
        responses: BTreeMap<String, InputResponse>,
    ) -> Result<TaskAck, McpError> {
        let responses = responses
            .into_iter()
            .map(|(key, response)| {
                let mut object = serde_json::Map::new();
                object.insert("action".into(), Value::String(response.action));
                if let Some(content) = response.content {
                    object.insert("content".into(), content);
                }
                (key, Value::Object(object))
            })
            .collect();
        let request = UpdateTaskRequest::new(UpdateTaskParams::new(task_id, responses));
        let result = self
            .send("tasks/update", ClientRequest::UpdateTaskRequest(request))
            .await?;
        decode_ack("tasks/update", result, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_service_errors_use_typed_summaries() {
        let error = ServiceError::McpError(rmcp::model::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "invalid parameters",
            None,
        ));
        assert!(matches!(
            task_service_error("tasks/update", error),
            McpError::TaskProtocol(detail) if detail == "tasks/update: JSON-RPC error code -32602"
        ));
        assert!(matches!(
            task_service_error("tasks/get", ServiceError::TransportClosed),
            McpError::TransportClosed(detail) if detail == "tasks/get: transport closed"
        ));
        assert!(matches!(
            task_service_error("tasks/cancel", ServiceError::Timeout {
                timeout: std::time::Duration::from_secs(1),
            }),
            McpError::TaskProtocol(detail) if detail == "tasks/cancel: request timeout"
        ));
    }

    fn wire(value: Value) -> ServerResult {
        serde_json::from_value(value).expect("SDK result union decodes")
    }

    #[tokio::test]
    async fn correlated_task_reply_preserves_nested_elicitation_schema() {
        let path = format!(
            "{}/tests/fixtures/mcp/get_input_required.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let mut envelope: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "details": {
                    "type": "object",
                    "properties": {"name": {"type": "string", "minLength": 3}}
                }
            },
            "required": ["details"]
        });
        envelope["result"]["inputRequests"]["elicit-1"]["params"]["requestedSchema"] =
            schema.clone();
        let pending = Mutex::new(HashSet::from([RequestId::Number(8)]));
        let input = serde_json::to_vec(&envelope).unwrap();
        let output = process_input(&input, &pending).await.unwrap().unwrap();
        let message: ServerJsonRpcMessage = serde_json::from_slice(&output).unwrap();
        let JsonRpcMessage::Response(response) = message else {
            panic!("expected response");
        };
        let ServerResult::GetTaskResult(result) = response.result else {
            panic!("expected typed task result");
        };
        let reply = decode_get(result, true).unwrap();
        assert_eq!(
            reply.input_requests.unwrap()["elicit-1"].params["requestedSchema"],
            schema
        );
        assert!(pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn stdio_result_shape_allows_object_and_rejects_malformed_result() {
        let pending = Mutex::new(HashSet::new());
        for (line, valid) in [
            (r#"{"jsonrpc":"2.0","id":1,"result":{}}"#, true),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete"}}"#,
                true,
            ),
            (r#"{"jsonrpc":"2.0","id":1,"result":null}"#, false),
            (r#"{"jsonrpc":"2.0","id":1,"result":"invalid"}"#, false),
            (
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"failed"}}"#,
                true,
            ),
        ] {
            assert_eq!(
                process_input(line.as_bytes(), &pending).await.is_ok(),
                valid,
                "{line}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_result_shape_is_checked_on_real_child_output() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete"}}' '{"jsonrpc":"2.0","id":2,"result":{}}' '{"jsonrpc":"2.0","id":3,"result":null}'"#,
        );
        let mut transport = StrictStdioTransport::new(cmd).unwrap();
        let response = transport.receive().await.expect("valid peer response");
        let rmcp::model::JsonRpcMessage::Response(response) = response else {
            panic!("expected response");
        };
        assert!(decode_ack("tasks/cancel", response.result, false).is_ok());
        let rmcp::model::JsonRpcMessage::Response(response) = transport
            .receive()
            .await
            .expect("valid empty update response")
        else {
            panic!("expected response");
        };
        assert!(decode_ack("tasks/update", response.result, true).is_ok());
        assert!(
            transport.receive().await.is_none(),
            "malformed response closes input"
        );
    }

    #[test]
    fn task_ack_union_accepts_only_explicit_complete_or_empty_update() {
        for (value, cancel, update) in [
            (serde_json::json!({}), false, true),
            (serde_json::json!({"resultType":"complete"}), true, true),
            (
                serde_json::json!({"resultType":"complete","_meta":{"x":1}}),
                true,
                true,
            ),
            // Reserved subscription metadata selects an earlier SDK union variant.
            // Reject it rather than mistake a subscription result for an ack.
            (
                serde_json::json!({"resultType":"complete","_meta":{"io.modelcontextprotocol/subscriptionId":1}}),
                false,
                false,
            ),
            (serde_json::json!({"resultType":"pending"}), false, false),
            (serde_json::json!({"unexpected":true}), false, false),
            (
                serde_json::json!({"resultType":"complete","unexpected":true}),
                false,
                false,
            ),
            (
                serde_json::json!({"resultType":"complete","content":[]}),
                false,
                false,
            ),
        ] {
            assert_eq!(
                decode_ack("tasks/cancel", wire(value.clone()), false).is_ok(),
                cancel,
                "{value}"
            );
            assert_eq!(
                decode_ack("tasks/update", wire(value.clone()), true).is_ok(),
                update,
                "{value}"
            );
        }
    }

    #[test]
    fn captured_results_pass_through_sdk_union_and_preserve_payloads() {
        let fixture = |name: &str| {
            let path = format!("{}/tests/fixtures/mcp/{name}", env!("CARGO_MANIFEST_DIR"));
            let envelope: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            wire(envelope["result"].clone())
        };
        let ServerResult::CreateTaskResult(created) = fixture("create_task.json") else {
            panic!("captured creation did not decode as CreateTaskResult");
        };
        let task = from_sdk_task(created.task);
        assert!(task.task_id.starts_with("task-"));
        assert_eq!(task.ttl_ms, Some(300_000));
        assert!(matches!(
            fixture("call_sync_reply.json"),
            ServerResult::CallToolResult(_)
        ));
        for name in [
            "get_working.json",
            "get_input_required.json",
            "get_completed.json",
            "get_completed_iserror.json",
            "get_failed.json",
            "get_cancelled.json",
        ] {
            let ServerResult::GetTaskResult(result) = fixture(name) else {
                panic!("{name} did not decode as GetTaskResult");
            };
            let reply = decode_get(result, false).expect("converts typed task");
            match name {
                "get_input_required.json" => assert!(!reply.input_requests.unwrap().is_empty()),
                "get_completed.json" => assert!(reply.result.unwrap().get("content").is_some()),
                "get_completed_iserror.json" => assert_eq!(reply.result.unwrap()["isError"], true),
                "get_failed.json" => assert_eq!(reply.error.unwrap().code, -32603),
                _ => {}
            }
        }
        for name in ["cancel_ack.json", "update_ack.json"] {
            assert!(decode_ack(name, fixture(name), false).is_ok());
        }
    }

    #[test]
    fn captured_resume_decodes_as_typed_update() {
        let path = format!(
            "{}/tests/fixtures/mcp/22_tasks_update_resume.request.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let request: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let request: ClientRequest = serde_json::from_value(request).expect("typed update decodes");
        let ClientRequest::UpdateTaskRequest(update) = request else {
            panic!("captured request must be tasks/update");
        };
        assert_eq!(
            update.params.input_responses["elicit-1"]["action"],
            "accept"
        );
        assert_eq!(
            update.params.input_responses["elicit-1"]["content"]["confirm"],
            true
        );
    }
}

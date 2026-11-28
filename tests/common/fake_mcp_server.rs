//! Fake MCP server binary for conformance tests.
//!
//! The fixture runs the real `rmcp` server machinery over stdio. Legacy
//! environment knobs remain available to existing MCP tests; `test/control/arm`
//! adds deterministic, re-armable task scripts for task-lifecycle tests.

// The `ServerHandler` trait declares RPITIT methods (`fn … -> impl Future`);
// clippy's suggestion to rewrite the impls as `async fn` would change the
// trait's object contract, so the manual form is intentional here.
#![allow(clippy::manual_async_fn)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientNotification, ClientRequest,
    ContentBlock, CustomRequest, CustomResult, DiscoverResult, ErrorCode, Implementation,
    InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ServerCapabilities, ServerConfig, ServerResult, SubscriptionFilter, Tool,
    ToolAnnotations,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer, SubscriptionContext};
use rmcp::{ErrorData as McpError, Service, ServiceExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

const CREATED_AT: &str = "2026-07-19T12:05:33Z";
const UPDATED_AT: &str = "2026-07-19T12:05:37Z";
const TTL_MS: u64 = 300_000;
const POLL_INTERVAL_MS: u64 = 1;

#[derive(Clone, Copy)]
enum TaskScript {
    Progress,
    InputRequired,
    /// 17.5b (AC2-a mutant enabler): two outstanding input-request keys;
    /// completes only when BOTH are answered. Synthetic (fake-authored, NOT a
    /// captured fixture — never added to manifest.json per C5).
    MultiInput,
    /// AC7: remains input-required long enough to observe the durable wait,
    /// then the server itself emits a terminal expiry signal. Synthetic,
    /// deterministic, and never added to the captured-fixture manifest.
    Expiry,
    Cancellation,
    Error,
    ChildExit,
    IsErrorCompleted,
    CancelReject,
}

impl TaskScript {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "progress" => Some(Self::Progress),
            "input-required" => Some(Self::InputRequired),
            "multi-input" => Some(Self::MultiInput),
            "expiry" => Some(Self::Expiry),
            "cancellation" => Some(Self::Cancellation),
            "error" => Some(Self::Error),
            "child-exit" => Some(Self::ChildExit),
            "isError-completed" => Some(Self::IsErrorCompleted),
            "cancel-reject" => Some(Self::CancelReject),
            _ => None,
        }
    }
}

struct Arm {
    remaining: u32,
    script: Option<TaskScript>,
}

struct TaskRecord {
    script: TaskScript,
    polls: u32,
    input_received: bool,
    /// 17.5b MultiInput: the input-request keys already answered. The task
    /// completes only when both `confirm` and `reason` are present.
    answered_keys: std::collections::HashSet<String>,
}

#[derive(Clone)]
struct FakeServer {
    fail_initialize: bool,
    hang_tools_list: bool,
    tool_error: bool,
    hang_call_tool: bool,
    emit_list_changed_after: Option<Duration>,
    list_changed_due: Arc<AtomicBool>,
    arms: Arc<Mutex<HashMap<String, Arm>>>,
    tasks: Arc<Mutex<HashMap<String, TaskRecord>>>,
    next_task: Arc<AtomicU32>,
    /// C-3: `FAKE_MCP_INIT_GATE=<dir>` blocks `initialize` on the FIFO `<dir>/release`.
    init_gate: Option<std::path::PathBuf>,
    era: String,
    rejected_version: Arc<AtomicBool>,
    catalog_changed: Arc<AtomicBool>,
}

impl FakeServer {
    fn from_env() -> Self {
        Self {
            fail_initialize: enabled("FAKE_MCP_FAIL_INITIALIZE"),
            hang_tools_list: enabled("FAKE_MCP_HANG_TOOLS_LIST"),
            tool_error: enabled("FAKE_MCP_TOOL_ERROR"),
            hang_call_tool: enabled("FAKE_MCP_HANG_CALL_TOOL"),
            emit_list_changed_after: duration_env("FAKE_MCP_EMIT_LIST_CHANGED_AFTER_MS"),
            list_changed_due: Arc::new(AtomicBool::new(false)),
            arms: Arc::new(Mutex::new(HashMap::new())),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_task: Arc::new(AtomicU32::new(1)),
            era: std::env::var("FAKE_MCP_ERA").unwrap_or_else(|_| "legacy".to_owned()),
            rejected_version: Arc::new(AtomicBool::new(false)),
            catalog_changed: Arc::new(AtomicBool::new(false)),
            init_gate: std::env::var_os("FAKE_MCP_INIT_GATE").map(std::path::PathBuf::from),
        }
    }
    fn start_list_changed_timer(&self) {
        if let Some(delay) = self.emit_list_changed_after {
            let due = Arc::clone(&self.list_changed_due);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                due.store(true, Ordering::SeqCst);
            });
        }
    }

    async fn emit_list_changed_if_due(&self, peer: &rmcp::Peer<RoleServer>) {
        if self.list_changed_due.swap(false, Ordering::SeqCst) {
            let _ = peer.notify_tool_list_changed().await;
        }
    }

    async fn arm(&self, params: Option<Value>) -> Result<Value, McpError> {
        let params =
            params.ok_or_else(|| McpError::invalid_params("missing arm parameters", None))?;
        let target = params
            .get("target")
            .and_then(Value::as_str)
            .filter(|target| !target.is_empty())
            .ok_or_else(|| {
                McpError::invalid_params("arm target must be a non-empty string", None)
            })?;
        let remaining = params
            .get("remaining")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|remaining| *remaining > 0)
            .ok_or_else(|| {
                McpError::invalid_params("arm remaining must be a positive u32", None)
            })?;
        let script = params
            .get("scenario")
            .or_else(|| params.get("case"))
            .and_then(Value::as_str)
            .or(Some(target))
            .and_then(TaskScript::parse);

        self.arms
            .lock()
            .await
            .insert(target.to_owned(), Arm { remaining, script });
        Ok(json!({ "resultType": "complete" }))
    }

    async fn consume_arm(&self, targets: &[&str]) -> Option<TaskScript> {
        let mut arms = self.arms.lock().await;
        for target in targets {
            let Some(arm) = arms.get_mut(*target) else {
                continue;
            };
            arm.remaining -= 1;
            let script = arm.script;
            if arm.remaining == 0 {
                arms.remove(*target);
            }
            return script;
        }
        None
    }

    async fn create_task(&self, script: TaskScript) -> Value {
        let task_id = format!(
            "fake-task-{}",
            self.next_task.fetch_add(1, Ordering::Relaxed)
        );
        self.tasks.lock().await.insert(
            task_id.clone(),
            TaskRecord {
                script,
                polls: 0,
                input_received: false,
                answered_keys: std::collections::HashSet::new(),
            },
        );
        task_create_reply(&task_id)
    }

    async fn task_get(&self, task_id: &str) -> Value {
        let mut tasks = self.tasks.lock().await;
        let Some(task) = tasks.get_mut(task_id) else {
            return missing_task_reply(task_id);
        };

        match task.script {
            TaskScript::Progress => {
                if task.polls == 0 {
                    task.polls += 1;
                    task_reply(task_id, "working", None)
                } else {
                    task_reply(
                        task_id,
                        "completed",
                        Some(json!({
                            "result": tool_result("progress completed", false),
                        })),
                    )
                }
            }
            TaskScript::InputRequired if !task.input_received => task_reply(
                task_id,
                "input_required",
                Some(json!({
                    "inputRequests": {
                        "confirm": {
                            "method": "elicitation/create",
                            "params": {
                                "message": "Confirm fake task?",
                                "requestedSchema": {
                                    "type": "object",
                                    "properties": { "confirm": { "type": "boolean" } },
                                    "required": ["confirm"]
                                },
                                "_meta": {
                                    "io.modelcontextprotocol/related-task": { "taskId": task_id }
                                }
                            }
                        }
                    }
                })),
            ),
            TaskScript::InputRequired => task_reply(
                task_id,
                "completed",
                Some(json!({ "result": tool_result("input accepted", false) })),
            ),
            TaskScript::MultiInput => {
                let both_answered =
                    task.answered_keys.contains("confirm") && task.answered_keys.contains("reason");
                if both_answered {
                    task_reply(
                        task_id,
                        "completed",
                        Some(json!({ "result": tool_result("both inputs accepted", false) })),
                    )
                } else {
                    // Re-emit BOTH outstanding keys until each is answered.
                    task_reply(
                        task_id,
                        "input_required",
                        Some(json!({
                            "inputRequests": {
                                "confirm": {
                                    "method": "elicitation/create",
                                    "params": {
                                        "message": "Confirm?",
                                        "requestedSchema": {
                                            "type": "object",
                                            "properties": { "confirm": { "type": "boolean" } },
                                            "required": ["confirm"]
                                        }
                                    }
                                },
                                "reason": {
                                    "method": "elicitation/create",
                                    "params": {
                                        "message": "Reason?",
                                        "requestedSchema": {
                                            "type": "object",
                                            "properties": { "reason": { "type": "string" } },
                                            "required": ["reason"]
                                        }
                                    }
                                }
                            }
                        })),
                    )
                }
            }
            TaskScript::Expiry if task.polls < 20 => {
                task.polls += 1;
                task_reply(
                    task_id,
                    "input_required",
                    Some(json!({
                        "inputRequests": {
                            "confirm": {
                                "method": "elicitation/create",
                                "params": {
                                    "message": "Answer before the remote task expires",
                                    "requestedSchema": {
                                        "type": "object",
                                        "properties": { "confirm": { "type": "boolean" } },
                                        "required": ["confirm"]
                                    }
                                }
                            }
                        }
                    })),
                )
            }
            TaskScript::Expiry => task_reply(
                task_id,
                "failed",
                Some(json!({
                    "statusMessage": "remote task TTL expired before input arrived",
                    "error": {
                        "code": -32001,
                        "message": "remote task TTL expired before input arrived",
                        "data": { "reason": "expired" }
                    }
                })),
            ),
            // Deliberately remains working after the cancel acknowledgement.
            TaskScript::Cancellation => task_reply(task_id, "working", None),
            // Acks nothing: tasks/cancel is REJECTED (see `task_cancel`); the
            // node must NOT be forged `Cancelled` (D1 mutant).
            TaskScript::CancelReject => task_reply(task_id, "working", None),
            TaskScript::Error => task_reply(
                task_id,
                "failed",
                Some(json!({
                    "statusMessage": "simulated protocol error",
                    "error": { "code": -32603, "message": "simulated protocol error" }
                })),
            ),
            TaskScript::ChildExit => task_reply(task_id, "working", None),
            TaskScript::IsErrorCompleted => task_reply(
                task_id,
                "completed",
                Some(json!({ "result": tool_result("simulated tool error", true) })),
            ),
        }
    }

    async fn task_cancel(&self, task_id: &str) -> Value {
        let tasks = self.tasks.lock().await;
        match tasks.get(task_id) {
            // Rejects cancellation with a NON-`complete` ack (not a handler
            // error, which rmcp surfaces as a transport closure). The driver
            // must refuse to forge `Cancelled` (R-15 / P9 / D1).
            Some(record) if matches!(record.script, TaskScript::CancelReject) => {
                json!({ "resultType": "rejected" })
            }
            Some(_) => json!({ "resultType": "complete" }),
            None => missing_task_reply(task_id),
        }
    }

    async fn task_update(&self, params: Option<Value>) -> Value {
        let Some(task_id) = params
            .as_ref()
            .and_then(|params| params.get("taskId"))
            .and_then(Value::as_str)
        else {
            return json!({ "resultType": "complete" });
        };
        // The answered keys arrive in `inputResponses` (R-6 correlation).
        let answered_keys: Vec<String> = params
            .as_ref()
            .and_then(|p| p.get("inputResponses"))
            .and_then(|v| v.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(task) = self.tasks.lock().await.get_mut(task_id) {
            match task.script {
                TaskScript::InputRequired if !answered_keys.is_empty() => {
                    task.input_received = true;
                }
                // 17.5b MultiInput: completes only when BOTH keys are answered.
                TaskScript::MultiInput => {
                    for key in answered_keys {
                        task.answered_keys.insert(key);
                    }
                }
                _ => {}
            }
        }
        json!({ "resultType": "complete" })
    }

    fn tools() -> Vec<Tool> {
        vec![
            tool(
                "echo",
                "Echoes back the input text",
                json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
                false,
            ),
            tool(
                "add",
                "Adds two numbers",
                json!({
                    "type": "object",
                    "properties": {
                        "a": { "type": "number" },
                        "b": { "type": "number" }
                    }
                }),
                true,
            ),
        ]
    }
}

impl ServerHandler for FakeServer {
    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, McpError>> + Send + '_ {
        async move {
            if self.era == "modern" {
                return Err(McpError::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    "method not found",
                    None,
                ));
            }
            if let Some(gate) = &self.init_gate {
                pass_init_gate(gate).await;
            }
            if self.fail_initialize {
                return Err(McpError::new(
                    ErrorCode::INTERNAL_ERROR,
                    "initialize rejected by FAKE_MCP_FAIL_INITIALIZE",
                    None,
                ));
            }
            if context.peer.peer_info().is_none() {
                context.peer.set_peer_info(request);
            }
            Ok(ServerHandler::get_info(self))
        }
    }

    fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<DiscoverResult, McpError>> + Send + '_ {
        async move {
            if self.era == "legacy" {
                return Err(McpError::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    "method not found",
                    None,
                ));
            }
            if self.era == "retry-modern" && !self.rejected_version.swap(true, Ordering::SeqCst) {
                capture(json!({"kind": "response", "id": context.id, "error_code": -32022}));
                return Err(McpError::unsupported_protocol_version(
                    ProtocolVersion::V_2026_07_28,
                    &[ProtocolVersion::V_2026_07_28],
                ));
            }
            let code = match self.era.as_str() {
                "mismatch" => Some(-32020),
                "missing-capability" => Some(-32021),
                _ => None,
            };
            if let Some(code) = code {
                return Err(McpError::new(
                    ErrorCode(code),
                    "fixture modern rejection",
                    None,
                ));
            }
            Ok(DiscoverResult::from_server_info(
                ServerHandler::supported_protocol_versions(self).into_owned(),
                ServerHandler::get_info(self),
            ))
        }
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        async move {
            if self.hang_tools_list {
                // C-3: `FAKE_MCP_LIST_ENTERED_FILE=<path>` is created on entry, so
                // a test can wait until the server is inside `tools/list`.
                if let Some(path) = std::env::var_os("FAKE_MCP_LIST_ENTERED_FILE") {
                    let _ = std::fs::write(path, b"entered");
                }
                std::future::pending::<Result<ListToolsResult, McpError>>().await
            } else {
                // This records receipt of tools/list only; it does not prove
                // that the client has installed the returned service.
                if let Some(path) = std::env::var_os("FAKE_MCP_LISTED_FILE") {
                    let _ = std::fs::write(path, b"listed");
                }
                let mut tools = Self::tools();
                if enabled("FAKE_MCP_MIXED_CATALOG") {
                    tools.push(tool(
                        "group__read",
                        "Tool requiring namespace escaping",
                        json!({"type": "object", "properties": {}}),
                        true,
                    ));
                }
                if self.catalog_changed.load(Ordering::SeqCst) {
                    tools.push(tool(
                        "new_tool",
                        "Added after subscription",
                        json!({
                            "type": "object", "properties": { "text": { "type": "string" } }
                        }),
                        true,
                    ));
                }
                Ok(ListToolsResult::with_all_items(tools))
            }
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        async move {
            if self.hang_call_tool {
                return std::future::pending::<Result<CallToolResponse, McpError>>().await;
            }
            let name = request.name.as_ref();
            if self.tool_error {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "error from {name}"
                ))])
                .into());
            }
            let arguments = request.arguments.unwrap_or_default();
            let text = match name {
                "echo" => format!(
                    "echo: {}",
                    arguments.get("text").and_then(Value::as_str).unwrap_or("")
                ),
                "new_tool" if self.catalog_changed.load(Ordering::SeqCst) => format!(
                    "new: {}",
                    arguments.get("text").and_then(Value::as_str).unwrap_or("")
                ),
                "add" => format!(
                    "{}",
                    arguments.get("a").and_then(Value::as_f64).unwrap_or(0.0)
                        + arguments.get("b").and_then(Value::as_f64).unwrap_or(0.0)
                ),
                other => format!("unknown tool: {other}"),
            };
            Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
        }
    }

    fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CustomResult, McpError>> + Send + '_ {
        async move {
            let value = match request.method.as_str() {
                "test/control/arm" => self.arm(request.params).await?,
                "tasks/get" => {
                    let task_id = request
                        .params
                        .as_ref()
                        .and_then(|params| params.get("taskId"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.task_get(task_id).await
                }
                "tasks/cancel" => {
                    let task_id = request
                        .params
                        .as_ref()
                        .and_then(|params| params.get("taskId"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.task_cancel(task_id).await
                }
                "tasks/update" => self.task_update(request.params).await,
                method => {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        method.to_owned(),
                        None,
                    ));
                }
            };
            Ok(CustomResult::new(value))
        }
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        std::env::var_os("FAKE_MCP_SUBSCRIPTION_TRIGGER")
            .map(|_| requested.supported_by(&ServerHandler::get_info(self).capabilities))
    }

    fn listen(
        &self,
        context: SubscriptionContext,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        async move {
            capture(
                json!({"kind": "subscription", "requested": context.requested(),
                "accepted": context.accepted()}),
            );
            if let Some(path) = std::env::var_os("FAKE_MCP_SUBSCRIPTION_READY_FILE") {
                std::fs::write(path, b"ready").expect("fixture subscription ready");
            }
            if let Some(path) = std::env::var_os("FAKE_MCP_SUBSCRIPTION_TRIGGER") {
                loop {
                    if std::path::Path::new(&path).exists() {
                        break;
                    }
                    tokio::select! {
                        _ = context.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
                self.catalog_changed.store(true, Ordering::SeqCst);
                context
                    .sink()
                    .notify_tool_list_changed()
                    .await
                    .map_err(|_| McpError::internal_error("fixture notification failed", None))?;
                capture(
                    json!({"kind": "subscription_notification", "method": "notifications/tools/list_changed"}),
                );
                if let Some(path) = std::env::var_os("FAKE_MCP_SUBSCRIPTION_SENT_FILE") {
                    std::fs::write(path, b"sent")
                        .expect("fixture subscription notification receipt");
                }
            }
            context.cancelled().await;
            Ok(())
        }
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
        if enabled("FAKE_MCP_TASKS") {
            capabilities.extensions.get_or_insert_default().insert(
                rmcp::model::TASKS_EXTENSION_ID.to_owned(),
                serde_json::Map::new(),
            );
        }
        InitializeResult::new(capabilities)
            .with_protocol_version(rmcp::model::ProtocolVersion::V_2024_11_05)
            .with_server_info(Implementation::new("fake-mcp-server", "0.1.0"))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        match self.era.as_str() {
            "modern" | "retry-modern" | "mismatch" | "missing-capability" => {
                Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
            }
            "dual" => Cow::Borrowed(&[
                ProtocolVersion::V_2026_07_28,
                ProtocolVersion::V_2025_11_25,
                ProtocolVersion::V_2024_11_05,
            ]),
            "legacy" if std::env::var_os("FAKE_MCP_HTTP_READY_FILE").is_some() => {
                Cow::Borrowed(&[ProtocolVersion::V_2026_07_28, ProtocolVersion::V_2024_11_05])
            }
            _ => Cow::Borrowed(&[ProtocolVersion::V_2024_11_05]),
        }
    }
}

/// `rmcp` correctly dispatches standard MCP methods into `ServerHandler`, but
/// its 2025 task variants cannot serialize the 2026 Tasks wire shape. This
/// service keeps normal MCP traffic on the real handler and only preserves the
/// task extension's observed bytes at that compatibility boundary.
#[derive(Clone)]
struct FakeService(FakeServer);

impl Service<RoleServer> for FakeService {
    fn handle_request(
        &self,
        request: ClientRequest,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ServerResult, McpError>> + Send + '_ {
        async move {
            let method = request.method().to_owned();
            let request_id = context.id.clone();
            let params = match &request {
                ClientRequest::InitializeRequest(req) => serde_json::to_value(&req.params)
                    .ok()
                    .map(|value| public_initialize(&value)),
                _ => None,
            };
            let meta = public_meta(&serde_json::to_value(&context.meta).unwrap_or(Value::Null));
            capture(
                json!({"kind": "request", "method": method, "id": context.id,
                "meta": meta, "initialize": params}),
            );
            if self.0.era == "retry-modern"
                && matches!(&request, ClientRequest::DiscoverRequest(_))
                && !self.0.rejected_version.swap(true, Ordering::SeqCst)
            {
                capture(json!({"kind": "response", "id": request_id, "error_code": -32022}));
                return Err(McpError::unsupported_protocol_version(
                    ProtocolVersion::V_2026_07_28,
                    &[ProtocolVersion::V_2026_07_28],
                ));
            }
            if matches!(&request, ClientRequest::DiscoverRequest(_)) {
                let code = match self.0.era.as_str() {
                    "mismatch" => Some(-32020),
                    "missing-capability" => Some(-32021),
                    _ => None,
                };
                if let Some(code) = code {
                    capture(json!({"kind": "response", "id": request_id, "error_code": code}));
                    return Err(McpError::new(
                        ErrorCode(code),
                        "fixture modern rejection",
                        None,
                    ));
                }
            }
            if self.0.era == "legacy" && matches!(&request, ClientRequest::DiscoverRequest(_)) {
                capture(json!({"kind": "response", "id": request_id, "error_code": -32601}));
                return Err(McpError::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    "method not found",
                    None,
                ));
            }
            if self.0.era == "modern" && matches!(&request, ClientRequest::InitializeRequest(_)) {
                capture(json!({"kind": "response", "id": request_id, "error_code": -32601}));
                return Err(McpError::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    "method not found",
                    None,
                ));
            }
            self.0.emit_list_changed_if_due(&context.peer).await;
            let result = match request {
                ClientRequest::CallToolRequest(request) => {
                    let tool_name = request.params.name.to_string();
                    if let Some(script) = self.0.consume_arm(&[&tool_name, "tools/call"]).await {
                        let reply = self.0.create_task(script).await;
                        if matches!(script, TaskScript::ChildExit) {
                            tokio::spawn(async {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                std::process::exit(0);
                            });
                        }
                        Ok(ServerResult::CustomResult(CustomResult::new(reply)))
                    } else {
                        Service::<RoleServer>::handle_request(
                            &self.0,
                            ClientRequest::CallToolRequest(request),
                            context,
                        )
                        .await
                    }
                }
                ClientRequest::GetTaskRequest(request) => Ok(ServerResult::CustomResult(
                    CustomResult::new(self.0.task_get(&request.params.task_id).await),
                )),
                ClientRequest::CancelTaskRequest(request) => Ok(ServerResult::CustomResult(
                    CustomResult::new(self.0.task_cancel(&request.params.task_id).await),
                )),
                ClientRequest::UpdateTaskRequest(request) => {
                    Ok(ServerResult::CustomResult(CustomResult::new(
                        self.0
                            .task_update(serde_json::to_value(request.params).ok())
                            .await,
                    )))
                }
                request => Service::<RoleServer>::handle_request(&self.0, request, context).await,
            };
            match &result {
                Ok(value) => {
                    let body = serde_json::to_value(value).unwrap_or(Value::Null);
                    capture(json!({"kind": "response", "id": request_id,
                        "result_type": body.get("resultType"), "protocol_version": body.get("protocolVersion")}));
                }
                Err(error) => capture(
                    json!({"kind": "response", "id": request_id, "error_code": error.code.0}),
                ),
            }
            result
        }
    }

    fn handle_notification(
        &self,
        notification: ClientNotification,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        async move {
            if matches!(
                &notification,
                ClientNotification::InitializedNotification(_)
            ) {
                capture(json!({"kind": "notification", "method": "notifications/initialized"}));
            }
            self.0.emit_list_changed_if_due(&context.peer).await;
            Service::<RoleServer>::handle_notification(&self.0, notification, context).await
        }
    }

    fn get_info(&self) -> ServerConfig {
        ServerHandler::get_info(&self.0)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        ServerHandler::supported_protocol_versions(&self.0)
    }
}

// Each capture file has one fixture process, but HTTP handlers and the SDK
// service can write concurrently on different runtime threads.
static CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Only public protocol metadata is recorded; no environment values or bearer tokens.
fn capture(value: Value) {
    if let Some(path) = std::env::var_os("FAKE_MCP_CAPTURE_FILE") {
        let mut record = serde_json::to_vec(&value).expect("serialize fixture capture");
        record.push(b'\n');
        let _guard = CAPTURE_LOCK.lock().expect("fixture capture lock");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open fixture capture");
        file.write_all(&record).expect("append fixture capture");
    }
}

fn public_meta(meta: &Value) -> Value {
    let mut public = serde_json::Map::new();
    for key in [
        "io.modelcontextprotocol/protocolVersion",
        "io.modelcontextprotocol/clientInfo",
        "io.modelcontextprotocol/clientCapabilities",
    ] {
        if let Some(value) = meta.get(key) {
            public.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(public)
}

fn public_initialize(params: &Value) -> Value {
    json!({
        "protocolVersion": params.get("protocolVersion"),
        "clientInfo": params.get("clientInfo"),
        "capabilities": params.get("capabilities")
    })
}

async fn capture_http(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.method().as_str().to_owned();
    let headers = request.headers();
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let version = header("mcp-protocol-version");
    let mcp_method = header("mcp-method");
    let name = header("mcp-name");
    let session_present = headers.contains_key("mcp-session-id");
    let authorization_present = headers.contains_key("authorization");
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .expect("fixture request body");
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    capture(
        json!({"kind": "http", "http_method": method, "method": body.get("method"),
        "id": body.get("id"), "meta": public_meta(body.pointer("/params/_meta").unwrap_or(&Value::Null)),
        "initialize": if body.get("method").and_then(Value::as_str) == Some("initialize") {
            body.get("params").map(public_initialize)
        } else { None },
        "protocol_version": version, "mcp_method": mcp_method, "mcp_name": name,
        "session_present": session_present, "authorization_present": authorization_present}),
    );
    if enabled("FAKE_MCP_HTTP_AUTH_REFUSAL") {
        capture(json!({"kind": "http_response", "status": 401, "session_present": false}));
        return axum::response::Response::builder()
            .status(401)
            .header("www-authenticate", "Bearer realm=\"mcp\"")
            .body(axum::body::Body::empty())
            .expect("fixture auth refusal");
    }
    if body.get("method").and_then(Value::as_str) == Some("server/discover") {
        if let Ok(mode) = std::env::var("FAKE_MCP_HTTP_DISCOVER_REJECTION") {
            let (content_type, payload) = if mode == "json" {
                (
                    "application/json",
                    json!({"jsonrpc": "2.0", "id": body.get("id"),
                    "error": {"code": -32601, "message": "method not found"}})
                    .to_string(),
                )
            } else {
                ("text/plain", "method not found".to_owned())
            };
            capture(json!({"kind": "http_response", "method": "server/discover",
                "id": body.get("id"), "status": 400, "session_present": false}));
            return axum::response::Response::builder()
                .status(400)
                .header("content-type", content_type)
                .body(axum::body::Body::from(payload))
                .expect("fixture rejection");
        }
    }
    let response = next
        .run(axum::extract::Request::from_parts(
            parts,
            axum::body::Body::from(bytes),
        ))
        .await;
    let discovery = body.get("method").and_then(Value::as_str) == Some("server/discover");
    let (parts, response_body) = response.into_parts();
    let json_response = parts
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if discovery && json_response {
        let bytes = axum::body::to_bytes(response_body, 1024 * 1024)
            .await
            .expect("fixture discovery response body");
        let response_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        capture(json!({"kind": "http_response", "method": "server/discover",
            "id": response_body.get("id"), "status": parts.status.as_u16(),
            "error_code": response_body.pointer("/error/code"),
            "session_present": parts.headers.contains_key("mcp-session-id")}));
        axum::response::Response::from_parts(parts, axum::body::Body::from(bytes))
    } else {
        capture(
            json!({"kind": "http_response", "method": body.get("method"),
            "status": parts.status.as_u16(),
            "session_present": parts.headers.contains_key("mcp-session-id")}),
        );
        axum::response::Response::from_parts(parts, response_body)
    }
}

async fn serve_http(service: FakeService, ready_file: std::path::PathBuf) {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture bind");
    let address = listener.local_addr().expect("fixture address");
    let server: StreamableHttpService<FakeServer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(service.0.clone()),
        Default::default(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let router = axum::Router::new()
        .nest_service("/mcp", server)
        .layer(axum::middleware::from_fn(capture_http));
    std::fs::write(ready_file, format!("http://{address}/mcp")).expect("fixture ready file");
    axum::serve(listener, router)
        .await
        .expect("fixture HTTP server");
}

fn enabled(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("1")
}

fn duration_env(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
}

fn tool(name: &'static str, description: &'static str, schema: Value, read_only: bool) -> Tool {
    Tool::new(
        name,
        description,
        Arc::new(schema.as_object().expect("tool schema object").clone()),
    )
    .with_annotations(ToolAnnotations::new().read_only(read_only))
}

fn task_create_reply(task_id: &str) -> Value {
    json!({
        "resultType": "task",
        "taskId": task_id,
        "status": "working",
        "createdAt": CREATED_AT,
        "lastUpdatedAt": CREATED_AT,
        "ttlMs": TTL_MS,
        "pollIntervalMs": POLL_INTERVAL_MS,
    })
}

fn task_reply(task_id: &str, status: &str, extra: Option<Value>) -> Value {
    let mut reply = serde_json::Map::from_iter([
        ("resultType".into(), json!("complete")),
        ("taskId".into(), json!(task_id)),
        ("status".into(), json!(status)),
        ("createdAt".into(), json!(CREATED_AT)),
        (
            "lastUpdatedAt".into(),
            json!(if status == "working" || status == "input_required" {
                CREATED_AT
            } else {
                UPDATED_AT
            }),
        ),
        ("ttlMs".into(), json!(TTL_MS)),
        ("pollIntervalMs".into(), json!(POLL_INTERVAL_MS)),
        ("requestState".into(), json!(task_id)),
    ]);
    if let Some(Value::Object(extra)) = extra {
        reply.extend(extra);
    }
    Value::Object(reply)
}

fn missing_task_reply(task_id: &str) -> Value {
    task_reply(
        task_id,
        "failed",
        Some(json!({
            "statusMessage": "unknown fake task",
            "error": { "code": -32602, "message": "unknown fake task" }
        })),
    )
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({
        "resultType": "complete",
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

/// C-3 AC4: announce arrival (`<dir>/entered`), then block until the test
/// opens the FIFO `<dir>/release` for writing (and writes a byte or closes it).
async fn pass_init_gate(dir: &std::path::Path) {
    let dir = dir.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::File::create(dir.join("entered"));
        let Ok(mut fifo) = std::fs::File::open(dir.join("release")) else {
            return;
        };
        let mut byte = [0u8; 1];
        let _ = std::io::Read::read(&mut fifo, &mut byte);
    })
    .await;
}

/// Q-6 AC1 witness: `FAKE_MCP_ENV_PROBE=<case>:<VAR>,...` with
/// `FAKE_MCP_ENV_PROBE_FILE=<path>` records, per case ID, only whether the
/// variable is present in THIS child's environment (`<case>=present|absent`).
/// No value, name or digest is ever written, so a receipt carries case IDs and
/// status only.
fn write_env_probe() {
    let (Some(cases), Some(path)) = (
        std::env::var_os("FAKE_MCP_ENV_PROBE"),
        std::env::var_os("FAKE_MCP_ENV_PROBE_FILE"),
    ) else {
        return;
    };
    let report: String = cases
        .to_string_lossy()
        .split(',')
        .filter_map(|case| case.split_once(':'))
        .map(|(case_id, var)| {
            let status = if std::env::var_os(var).is_some() {
                "present"
            } else {
                "absent"
            };
            format!("{case_id}={status}\n")
        })
        .collect();
    let _ = std::fs::write(path, report);
}

#[tokio::main]
async fn main() {
    if let Some(delay) = duration_env("FAKE_MCP_DROP_AFTER_MS") {
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            std::process::exit(0);
        });
    }

    write_env_probe();
    capture(json!({"kind": "process", "pid": std::process::id()}));
    let fake = FakeServer::from_env();
    fake.start_list_changed_timer();
    let service = FakeService(fake);
    if let Some(path) = std::env::var_os("FAKE_MCP_HTTP_READY_FILE") {
        serve_http(service, path.into()).await;
        return;
    }
    // Capture the wire before the SDK concurrently dispatches requests and
    // notifications; handler-entry order is not a receipt-order witness.
    let (reader, mut writer) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
        let mut line = Vec::new();
        loop {
            line.clear();
            match stdin.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                if message.get("method").and_then(Value::as_str).is_some() {
                    capture(json!({"kind": "stdio", "method": message.get("method"),
                        "id": message.get("id")}));
                }
            }
            if writer.write_all(&line).await.is_err() {
                break;
            }
        }
    });
    match service.serve((reader, tokio::io::stdout())).await {
        Ok(running) => {
            let _ = running.waiting().await;
        }
        Err(error) => eprintln!("fake-mcp-server failed: {error}"),
    }
    // C-3 AC6: a server that ignores stdin EOF; only a kill ends it.
    if enabled("FAKE_MCP_IGNORE_STDIN_EOF") {
        std::future::pending::<()>().await;
    }
}

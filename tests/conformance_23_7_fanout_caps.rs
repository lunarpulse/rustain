#![cfg(all(feature = "openai", feature = "mcp"))]
//! Story 23.7 (AC7) — runner-wide live-child caps, witnessed through real
//! launches (plan `## Verification`, AC7 bullet).
//!
//! Front doors: (a) a real foreground turn (`run_turn`) whose scripted model
//! emits `task` tool calls that travel through the real `ToolScheduler`,
//! `CompositeToolsetAdapter` and `SubagentProvider` into the real
//! `InProcessSubagentRunner`; (b) the real `ForkJoinExecutor` (flat and nested
//! waves) into the same runner. The provider is the production OpenAI-compatible
//! adapter built by `provider_factory`, pointed at a scripted loopback listener
//! (127.0.0.1 only, no hosted credential). Children are held at the listener
//! behind a gate, so "live" is a fact observed at the wire and at the runner
//! port, not an assumption.
//!
//! What is observed (nothing here calls the limiter):
//! * every admission/refusal at the `SubagentRunner` port (a recording wrapper:
//!   `Decision::{Admitted, Refused{scope,limit,attempt}, Failed}`);
//! * simultaneously live children = admissions minus terminal states seen on the
//!   child's own status stream (`Tap::peak`);
//! * provider requests in flight / total per child at the listener;
//! * for the "no resources for a refused child" claim: the provider request
//!   count and a counting `IsolationProvider` (workspace allocations).
//!
//! Covered: equality admits, one over refuses, zero cap denies (global and
//! per-parent), global cap below the parent sum and per-parent cap below the
//! global cap with racing waves behind a launch barrier, independent waves are
//! independent parents, direct and wave launches share one owner, a malformed
//! multiplicative wave is refused before any launch, capacity returns after
//! refusal / cancel / panic / failed launch, a waiting coordinator occupies a
//! live slot but never the single leaf execution slot, refusal text carries
//! cap + attempt and no content.
//!
//! Known seams (see the story report): the runner exposes no live-child
//! accessor and no production config knob for the caps, so the caps are set
//! through `with_fan_out_caps`; a wave surfaces a refused spoke only as
//! `SpokeResult::Failed` (the typed refusal is visible at the runner port, not
//! in the wave result); the direct `task` capability counts every launch under
//! one session-root parent, so two sessions are one parent
//! (`two_sessions_direct_children_are_not_one_parent` witnesses this).

use std::collections::{BTreeSet, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Barrier, Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;

use rustain::adapters::agent_registry::AgentRegistry;
use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use rustain::adapters::provider::{ProviderRegistry, ProviderRouter};
use rustain::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use rustain::domain::clock::{Clock, MockClock, SystemClock};
use rustain::domain::errors::{PermissionError, ToolError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::UsageLedgerEntry;
use rustain::domain::models::capability_registry::{RegisterHandle, RegisteredCapability};
use rustain::domain::models::orchestration::{
    FORK_JOIN_SPAWN_CAP, ForkJoinOutcome, MAX_NESTED_BREADTH, OrchestrationError, SpokeResult,
    SpokeRole, SpokeSpec, WaitPolicy,
};
use rustain::domain::models::pricing::PricingConfig;
use rustain::domain::models::{
    AgentId, AgentLaunchSpec, CapabilityId, CapabilityToken, CompletionOptions, Conversation,
    EscalationReason, FileOperation, IsolationError, IsolationHandle, Message, MessageRole,
    ModelCapability, ModelDescriptor, ModelTier, NodeState, PathAccessType, PermissionMode,
    ProviderConfig, ProviderDescriptor, SandboxPolicy, SubagentError, TaskHandle, ToolDefinition,
    ToolPolicy, ToolResult, TrustTier, TurnOrigin, UnifiedDiff,
};
use rustain::domain::ports::{
    AuthorityProvider, ForkJoinRequest, IsolationProvider, ProviderInfoPort, SecurityPort,
    StreamingProvider, SubagentRunner, ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::model_router::ResolvedModel;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::orchestrator::ForkJoinExecutor;
use rustain::infrastructure::provider_factory::build_provider_for_config_with_key;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::runtime::turn::run_turn;
use rustain::infrastructure::subagent::{ChildBudgetPolicy, NodeTree, SubagentSpool};
use rustain::infrastructure::supervisor::Supervisor;

/// Hard cap on every wait; nothing here synchronises on a fixed sleep.
const LIMIT: Duration = Duration::from_secs(30);

/// How long a capacity-return retry loop keeps trying before it gives up.
const RETRY_WINDOW: Duration = Duration::from_secs(120);

const KEY: &str = "KEY-FG-237-CANARY";
const FG_MODEL: &str = "fg-frontier";

// ───────────────────────── scripted loopback listener ─────────────────────────

#[derive(Clone, Debug)]
struct Captured {
    path: String,
    raw: String,
    json: Value,
}

impl Captured {
    fn mentions(&self, marker: &str) -> bool {
        self.raw.contains(marker)
    }

    fn is_foreground(&self) -> bool {
        self.mentions("FGMARK")
    }

    fn messages(&self) -> Vec<Value> {
        self.json["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn has_tool_result(&self) -> bool {
        self.messages().iter().any(|m| m["role"] == "tool")
    }

    /// The content of every `tool` message (what the model was told).
    fn tool_results(&self) -> Vec<String> {
        self.messages()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The alphanumeric run that follows `marker`.
    fn tag_after(&self, marker: &str) -> Option<String> {
        let start = self.raw.find(marker)? + marker.len();
        Some(
            self.raw[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect(),
        )
    }

    /// The comma separated tags the scripted foreground is asked to delegate.
    fn tags(&self) -> Vec<String> {
        let Some(start) = self.raw.find("TAGS=").map(|at| at + "TAGS=".len()) else {
            return Vec::new();
        };
        let list: String = self.raw[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == ',')
            .collect();
        list.split(',')
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// Held between the first and the last byte of a streamed reply.
struct Gate {
    reached: Semaphore,
    release: Semaphore,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }

    /// Resolves once `count` held replies have written their head.
    async fn reached(&self, count: usize) {
        for _ in 0..count {
            tokio::time::timeout(LIMIT, self.reached.acquire())
                .await
                .expect("a held reply must be reached")
                .expect("gate closed")
                .forget();
        }
    }

    /// Releases every held reply, now and later.
    fn open(&self) {
        self.release.add_permits(1 << 16);
    }
}

struct Reply {
    status: u16,
    head: String,
    tail: String,
    hold: Option<Arc<Gate>>,
}

fn frame(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

/// Prompt and completion counters of an ordinary scripted reply.
const USUAL_USAGE: (u32, u32) = (11, 7);
/// A tag containing `BIG` reports these counters instead.
const BIG_USAGE: (u32, u32) = (1_000, 500);

fn usage_event(usage: Option<(u32, u32)>) -> Vec<Value> {
    usage
        .map(|(prompt, completion)| {
            json!({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": completion}})
        })
        .into_iter()
        .collect()
}

fn frame_with_usage(mut events: Vec<Value>, usage: Option<(u32, u32)>) -> String {
    events.extend(usage_event(usage));
    frame(&events)
}

impl Reply {
    fn text(text: &str, hold: Option<&Arc<Gate>>) -> Self {
        Self::text_with(text, hold, Some(USUAL_USAGE))
    }

    fn text_with(text: &str, hold: Option<&Arc<Gate>>, usage: Option<(u32, u32)>) -> Self {
        match hold {
            None => Self {
                status: 200,
                head: format!(
                    "{}data: [DONE]\n\n",
                    frame_with_usage(
                        vec![
                            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]})
                        ],
                        usage,
                    )
                ),
                tail: String::new(),
                hold: None,
            },
            Some(gate) => Self {
                status: 200,
                head: frame(&[
                    json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
                ]),
                tail: format!(
                    "{}data: [DONE]\n\n",
                    frame_with_usage(
                        vec![
                            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
                        ],
                        usage,
                    )
                ),
                hold: Some(gate.clone()),
            },
        }
    }

    fn tools(calls: &[(String, String, String)]) -> Self {
        Self::tools_with(calls, Some(USUAL_USAGE))
    }

    fn tools_with(calls: &[(String, String, String)], usage: Option<(u32, u32)>) -> Self {
        let calls: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(index, (id, name, arguments))| {
                json!({"index": index, "id": id, "type": "function",
                       "function": {"name": name, "arguments": arguments}})
            })
            .collect();
        let event = json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}, "finish_reason": "tool_calls"}]});
        Self {
            status: 200,
            head: format!("{}data: [DONE]\n\n", frame_with_usage(vec![event], usage)),
            tail: String::new(),
            hold: None,
        }
    }

    fn unscripted() -> Self {
        Self {
            status: 400,
            head: json!({"error": {"message": "unscripted request"}}).to_string(),
            tail: String::new(),
            hold: None,
        }
    }
}

type Handler = Arc<dyn Fn(&Captured) -> Reply + Send + Sync>;

struct ListenerState {
    chat: parking_lot::Mutex<Vec<Captured>>,
    /// Child (non-foreground) requests currently being served.
    inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    handler: Handler,
}

/// Counts one child request as in flight until its reply is fully written.
struct Flight(Arc<ListenerState>);

impl Flight {
    fn enter(state: &Arc<ListenerState>) -> Self {
        let now = state.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_inflight.fetch_max(now, Ordering::SeqCst);
        Self(state.clone())
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Listener {
    addr: SocketAddr,
    state: Arc<ListenerState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    async fn start(handler: Handler) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = socket.local_addr().expect("local addr");
        let state = Arc::new(ListenerState {
            chat: parking_lot::Mutex::new(Vec::new()),
            inflight: AtomicUsize::new(0),
            max_inflight: AtomicUsize::new(0),
            handler,
        });
        let shared = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = socket.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, shared.clone()));
            }
        });
        Self { addr, state, task }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn chat(&self) -> Vec<Captured> {
        self.state.chat.lock().clone()
    }

    /// Requests made by children (everything that is not the foreground).
    fn child_requests(&self) -> Vec<Captured> {
        self.chat()
            .into_iter()
            .filter(|c| !c.is_foreground())
            .collect()
    }

    /// Distinct `CHILDMARK-<tag>` tags the children's requests carried.
    fn child_tags(&self) -> BTreeSet<String> {
        self.child_requests()
            .iter()
            .filter_map(|c| c.tag_after("CHILDMARK-"))
            .collect()
    }

    fn max_inflight(&self) -> usize {
        self.state.max_inflight.load(Ordering::SeqCst)
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Captured> {
    let mut buffer = Vec::new();
    let head_end = loop {
        let mut chunk = [0_u8; 4096];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?.to_owned();
    let mut length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = [0_u8; 8192];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let raw = String::from_utf8_lossy(&body).into_owned();
    let json = serde_json::from_str(&raw).unwrap_or(Value::Null);
    Some(Captured { path, raw, json })
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Status",
    }
}

async fn write_chunk(stream: &mut TcpStream, data: &str) {
    if data.is_empty() {
        return;
    }
    let framed = format!("{:x}\r\n{data}\r\n", data.len());
    let _ = stream.write_all(framed.as_bytes()).await;
}

async fn serve(mut stream: TcpStream, state: Arc<ListenerState>) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    if !request.path.ends_with("/chat/completions") {
        let body = r#"{"error":{"message":"no such route"}}"#;
        let response = format!(
            "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    state.chat.lock().push(request.clone());
    let _flight = (!request.is_foreground()).then(|| Flight::enter(&state));
    let reply = (state.handler)(&request);
    let status = reply.status;
    match &reply.hold {
        None => {
            let body = format!("{}{}", reply.head, reply.tail);
            let content_type = if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                reason(status),
                body.len(),
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Some(hold) => {
            let headers = format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                reason(status),
            );
            let _ = stream.write_all(headers.as_bytes()).await;
            write_chunk(&mut stream, &reply.head).await;
            let _ = stream.flush().await;
            hold.reached.add_permits(1);
            let granted = tokio::time::timeout(LIMIT, hold.release.acquire()).await;
            if let Ok(Ok(permit)) = granted {
                permit.forget();
            }
            write_chunk(&mut stream, &reply.tail).await;
            let _ = stream.write_all(b"0\r\n\r\n").await;
        }
    }
    let _ = stream.shutdown().await;
}

/// The foreground delegates one `task` call per requested tag, then answers.
/// A child answers `ANSWER-<tag>`, held behind `gate`.
fn script(gate: Arc<Gate>) -> Handler {
    Arc::new(move |request: &Captured| {
        if request.is_foreground() {
            if request.has_tool_result() {
                Reply::text("FG-FINAL", None)
            } else {
                let calls: Vec<(String, String, String)> = request
                    .tags()
                    .into_iter()
                    .map(|tag| {
                        let mut input = json!({
                            "description": format!("work {tag}"),
                            "prompt": format!("CHILDMARK-{tag} do the work"),
                        });
                        if tag.contains("ISO") {
                            input["subagent_type"] = json!("isolated-worker");
                        }
                        (format!("call-{tag}"), "task".to_owned(), input.to_string())
                    })
                    .collect();
                Reply::tools(&calls)
            }
        } else {
            match request.tag_after("CHILDMARK-") {
                // A `TOOL`/`UNK` child runs one tool round first; `UNK` reports no
                // usage for that operation (its counters are not established).
                Some(tag)
                    if (tag.contains("TOOL") || tag.contains("UNK"))
                        && !request.has_tool_result() =>
                {
                    let call = (
                        format!("read-{tag}"),
                        "Read".to_owned(),
                        json!({}).to_string(),
                    );
                    Reply::tools_with(&[call], (!tag.contains("UNK")).then_some(USUAL_USAGE))
                }
                Some(tag) => Reply::text_with(
                    &format!("ANSWER-{tag}"),
                    Some(&gate),
                    Some(if tag.contains("BIG") {
                        BIG_USAGE
                    } else {
                        USUAL_USAGE
                    }),
                ),
                None => Reply::unscripted(),
            }
        }
    })
}

// ───────────────────────── ports under the real stack ─────────────────────────

struct Yolo;

#[async_trait]
impl SecurityPort for Yolo {
    fn check_blocklist(&self, _command: &str) -> Result<(), PermissionError> {
        Ok(())
    }
    fn check_workspace_access(
        &self,
        _path: &std::path::Path,
        _op: FileOperation,
    ) -> Result<PathAccessType, PermissionError> {
        Ok(PathAccessType::Workspace)
    }
    fn current_mode(&self) -> PermissionMode {
        PermissionMode::Yolo
    }
    fn set_mode(&self, _mode: PermissionMode) {}
}

struct ChildTools;

#[async_trait]
impl ToolSetPort for ChildTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "Read".to_owned(),
            description: "Read tool".to_owned(),
            input_schema: json!({"type": "object", "properties": {}}),
            parallel_safe: true,
        }]
    }
    async fn execute(
        &self,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            tool_use_id: String::new(),
            content: "READ-CANARY".to_owned(),
            is_error: false,
            images: Vec::new(),
        })
    }
}

struct NoTools;

#[async_trait]
impl ToolSetPort for NoTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }
    async fn execute(
        &self,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::NotFound("no builtin tools".into()))
    }
}

/// The same wrapper startup hands the `SubagentProvider` (registry + router).
struct WorldInfo {
    router: Arc<ProviderRouter>,
    registry: Arc<ProviderRegistry>,
}

impl ProviderInfoPort for WorldInfo {
    fn active_delegate_id(&self) -> String {
        self.router.active_delegate_id()
    }
    fn get_model(&self, provider_id: &str, model_id: &str) -> Option<ModelDescriptor> {
        self.registry.get_model(provider_id, model_id)
    }
    fn get_model_provider(&self, model_id: &str, prefer: Option<&str>) -> Option<String> {
        self.registry.get_model_provider(model_id, prefer)
    }
    fn list_providers(&self) -> Vec<ProviderDescriptor> {
        self.registry.list_providers()
    }
    fn list_models_by_provider(&self, provider_id: &str) -> Vec<ModelDescriptor> {
        self.registry.list_models_by_provider(provider_id)
    }
    fn get_provider(&self, provider_id: &str) -> Option<Arc<dyn StreamingProvider>> {
        self.router.get_provider(provider_id)
    }
    fn set_active_provider(
        &self,
        provider_id: &str,
    ) -> Result<(), rustain::domain::errors::ProviderError> {
        self.router.set_active(provider_id)
    }
    fn now_unix(&self) -> i64 {
        chrono::Utc::now().timestamp()
    }
    fn today_start_unix_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// The real adapter, except that a request whose messages carry `PANICMARK`
/// panics inside the provider call: a child that panics mid-run.
struct PanicOn(Arc<dyn StreamingProvider>);

#[async_trait]
impl StreamingProvider for PanicOn {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<
        BoxStream<'static, rustain::domain::models::StreamChunk>,
        rustain::domain::errors::ProviderError,
    > {
        if messages.iter().any(|m| m.content.contains("PANICMARK")) {
            panic!("scripted provider panic");
        }
        self.0.stream_completion(messages, options).await
    }
    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        self.0.abort().await
    }
    fn provider_id(&self) -> String {
        self.0.provider_id()
    }
    fn list_models(&self) -> Vec<ModelDescriptor> {
        self.0.list_models()
    }
    fn default_context_window(&self, model: &str) -> Option<u32> {
        self.0.default_context_window(model)
    }
    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        self.0.health_check().await
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        self.0.connectivity_probe().await
    }
}

/// Holds a workspace removal until the test releases it.
struct StopGate {
    entered: Semaphore,
    release: Semaphore,
}

impl StopGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }

    /// Resolves once a removal is in progress.
    async fn entered(&self) {
        tokio::time::timeout(LIMIT, self.entered.acquire())
            .await
            .expect("a workspace removal must start")
            .expect("gate closed")
            .forget();
    }

    fn release(&self) {
        self.release.add_permits(1 << 16);
    }
}

/// An isolation backend that counts every workspace allocation. Without `hold`
/// it then fails closed (an admitted child reaches it, a refused child never
/// does); with `hold` it hands out a real scratch directory and parks `stop`
/// until released.
struct CountingIsolation {
    starts: Arc<AtomicUsize>,
    hold: Option<Arc<StopGate>>,
}

#[async_trait]
impl IsolationProvider for CountingIsolation {
    async fn start(&self, _lower: &std::path::Path) -> Result<IsolationHandle, IsolationError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        if self.hold.is_none() {
            return Err(IsolationError::FailClosed {
                reason: "counted".into(),
            });
        }
        let dir = tempfile::tempdir().map_err(|error| IsolationError::FailClosed {
            reason: error.to_string(),
        })?;
        let canonical = dir
            .path()
            .canonicalize()
            .map_err(|error| IsolationError::FailClosed {
                reason: error.to_string(),
            })?;
        Ok(IsolationHandle::new(
            dir,
            canonical,
            rustain::domain::models::ProvisioningTier::ScratchCopy,
            0,
        ))
    }
    async fn diff(&self, _h: &IsolationHandle) -> Result<UnifiedDiff, IsolationError> {
        assert!(
            self.hold.is_some(),
            "a failed-closed start never yields a handle"
        );
        Ok(UnifiedDiff::new(
            rustain::domain::models::ProvisioningTier::ScratchCopy,
            String::new(),
        ))
    }
    async fn stop(&self, h: IsolationHandle) -> Result<(), IsolationError> {
        let hold = self
            .hold
            .as_ref()
            .expect("a failed-closed start never yields a handle");
        hold.entered.add_permits(1);
        if let Ok(Ok(permit)) = tokio::time::timeout(LIMIT, hold.release.acquire()).await {
            permit.forget();
        }
        h.mark_stopped();
        Ok(())
    }
}

// ───────────────────────── the recording runner port ─────────────────────────

/// One admission verdict as the runner port returned it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Decision {
    Admitted(String),
    Refused {
        scope: String,
        limit: usize,
        attempt: String,
    },
    /// A launch that failed for a reason other than a fan-out refusal.
    Failed(String),
}

struct TapState {
    decisions: parking_lot::Mutex<Vec<Decision>>,
    /// Admitted children whose terminal state has not been seen yet.
    live: AtomicUsize,
    peak: AtomicUsize,
    decided: watch::Sender<usize>,
}

impl TapState {
    fn decide(&self, decision: Decision) {
        self.decisions.lock().push(decision);
        self.decided.send_modify(|count| *count += 1);
    }
}

/// Wraps the real runner. It records every verdict, observes each admitted
/// child's terminal state on its own status stream (the relay forwards every
/// state unchanged), and can hold every launch behind a barrier so that a race
/// is a race. `force_non_isolated` is the only behavioural change: the
/// copy-on-write backend is not under test, and an isolated launch without one
/// is refused before any request.
struct Tap {
    inner: Arc<dyn SubagentRunner>,
    force_non_isolated: bool,
    barrier: Option<Arc<Barrier>>,
    state: Arc<TapState>,
}

#[async_trait]
impl SubagentRunner for Tap {
    async fn launch(
        &self,
        mut spec: AgentLaunchSpec,
        cancel: CancellationToken,
        parent: Option<&TaskHandle>,
        agent_id: AgentId,
    ) -> Result<TaskHandle, SubagentError> {
        if self.force_non_isolated {
            spec.isolated = false;
        }
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        match self.inner.launch(spec, cancel, parent, agent_id).await {
            Ok(mut handle) => {
                let live = self.state.live.fetch_add(1, Ordering::SeqCst) + 1;
                self.state.peak.fetch_max(live, Ordering::SeqCst);
                self.state
                    .decide(Decision::Admitted(handle.agent_id.as_str().to_owned()));
                let (relay_tx, relay_rx) = mpsc::channel::<NodeState>(512);
                let mut upstream = std::mem::replace(&mut handle.status_rx, relay_rx);
                let state = self.state.clone();
                tokio::spawn(async move {
                    let mut released = false;
                    while let Some(node) = upstream.recv().await {
                        if node.is_terminal() && !released {
                            released = true;
                            state.live.fetch_sub(1, Ordering::SeqCst);
                        }
                        let _ = relay_tx.send(node).await;
                    }
                    if !released {
                        state.live.fetch_sub(1, Ordering::SeqCst);
                    }
                });
                Ok(handle)
            }
            Err(SubagentError::FanOutRefused {
                scope,
                limit,
                attempt,
            }) => {
                self.state.decide(Decision::Refused {
                    scope: scope.to_owned(),
                    limit,
                    attempt: attempt.clone(),
                });
                Err(SubagentError::FanOutRefused {
                    scope,
                    limit,
                    attempt,
                })
            }
            Err(other) => {
                self.state.decide(Decision::Failed(other.to_string()));
                Err(other)
            }
        }
    }

    async fn release_capture(&self, agent_id: &AgentId) {
        self.inner.release_capture(agent_id).await;
    }
}

impl Tap {
    async fn decisions_reach(&self, count: usize) {
        let mut rx = self.state.decided.subscribe();
        tokio::time::timeout(LIMIT, rx.wait_for(|seen| *seen >= count))
            .await
            .expect("the launch verdicts must arrive")
            .expect("verdict channel open");
    }

    fn decisions(&self) -> Vec<Decision> {
        self.state.decisions.lock().clone()
    }

    /// The most children ever simultaneously live (admissions minus terminals).
    fn peak(&self) -> usize {
        self.state.peak.load(Ordering::SeqCst)
    }

    /// Admitted children whose terminal state has not been seen.
    fn live(&self) -> usize {
        self.state.live.load(Ordering::SeqCst)
    }
}

fn admitted_of(decisions: &[Decision]) -> Vec<String> {
    decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Admitted(id) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// `(scope, limit, attempt)` of every refusal.
fn refused_of(decisions: &[Decision]) -> Vec<(String, usize, String)> {
    decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Refused {
                scope,
                limit,
                attempt,
            } => Some((scope.clone(), *limit, attempt.clone())),
            _ => None,
        })
        .collect()
}

fn failed_launches_of(decisions: &[Decision]) -> usize {
    decisions
        .iter()
        .filter(|d| matches!(d, Decision::Failed(_)))
        .count()
}

/// The session usage ledger as the runner sees it: every appended row, in order.
#[derive(Default)]
struct RecordingLedger {
    rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
}

#[async_trait]
impl rustain::domain::ports::UsageLedgerPort for RecordingLedger {
    async fn append(
        &self,
        entry: UsageLedgerEntry,
    ) -> Result<(), rustain::domain::errors::StorageError> {
        self.rows.lock().push(entry);
        Ok(())
    }
    async fn read_session(
        &self,
        _session_id: &str,
    ) -> Result<Vec<UsageLedgerEntry>, rustain::domain::errors::StorageError> {
        Ok(self.rows.lock().clone())
    }
    async fn read_since(
        &self,
        _since_unix_ms: i64,
        _mode: rustain::domain::ports::LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, rustain::domain::errors::StorageError> {
        Ok(self.rows.lock().clone())
    }
}

// ───────────────────────── the world ─────────────────────────

#[derive(Clone, Copy)]
enum Isolation {
    /// Waves run with `isolated` cleared: no workspace backend.
    Off,
    /// Waves keep `isolated`: every admitted child allocates (and fails closed).
    CountingFailClosed,
    /// Waves keep `isolated`; each child gets a real (scratch) workspace whose
    /// removal is held until the test releases `stop_gate`.
    HoldStop,
}

#[derive(Clone, Copy)]
struct Cfg {
    global: usize,
    per_parent: usize,
    /// Scarce leaf execution slots of the wave supervisor.
    leaf_slots: usize,
    isolation: Isolation,
    /// Every launch waits here until this many launches are in flight.
    launch_barrier: Option<usize>,
    /// Story 23.7 (AC5/AC6): the per-child allowance, when configured.
    limits: Option<Limits>,
    /// Worktree isolation selected: an isolated direct `task` is refused (D-93).
    refuse_isolated_direct: bool,
}

/// The configured per-child allowance of a metered world.
#[derive(Clone, Copy)]
struct Limits {
    tokens: Option<u64>,
    cost_micros: Option<u64>,
    /// Whether the price table names the served models (1 and 2 USD/Mtok).
    priced: bool,
    time_ms: Option<u64>,
}

impl Limits {
    fn tokens(limit: u64) -> Self {
        Self {
            tokens: Some(limit),
            cost_micros: None,
            priced: true,
            time_ms: None,
        }
    }
}

impl Cfg {
    fn caps(global: usize, per_parent: usize) -> Self {
        Self {
            global,
            per_parent,
            leaf_slots: FORK_JOIN_SPAWN_CAP,
            isolation: Isolation::Off,
            launch_barrier: None,
            limits: None,
            refuse_isolated_direct: false,
        }
    }

    fn metered(mut self, limits: Limits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn raced(mut self, launches: usize) -> Self {
        self.launch_barrier = Some(launches);
        self
    }
}

fn descriptor(model: &str, window: u32) -> ModelDescriptor {
    ModelDescriptor {
        model_id: model.to_owned(),
        display_name: model.to_owned(),
        provider_id: "fg".to_owned(),
        context_window: window,
        capabilities: HashSet::from([ModelCapability::ToolUse]),
        pricing_tier: None,
        stale: false,
        wire_model_id: None,
        reasoning: None,
    }
}

fn entry(model: &str, base_url: &str) -> ProviderConfig {
    ProviderConfig {
        provider_id: "fg".to_owned(),
        model_id: model.to_owned(),
        api_key_env: String::new(),
        auth_header: None,
        enabled: true,
        kind: Some("openai-compatible".to_owned()),
        base_url: Some(base_url.to_owned().into()),
        context_window: None,
        supports_tools: Some(true),
        discover_models: false,
        model_filter: vec!["*".to_owned()],
        cache_ttl_seconds: 3600,
        effort_dialect: None,
    }
}

struct World {
    fg: Listener,
    gate: Arc<Gate>,
    tap: Arc<Tap>,
    executor: ForkJoinExecutor,
    cta: Arc<CompositeToolsetAdapter>,
    router: Arc<ProviderRouter>,
    isolation_starts: Arc<AtomicUsize>,
    stop_gate: Arc<StopGate>,
    ledger: Arc<RecordingLedger>,
    /// The supervisor's clock. Its spawn-rate window (16 per second per
    /// coordinator) would otherwise never expire on a frozen clock, so a retry
    /// loop under load could exhaust it: every retry round moves the clock on.
    clock: Arc<MockClock>,
    _events: mpsc::UnboundedReceiver<AppEvent>,
    _registration: RegisterHandle,
    _tmp: tempfile::TempDir,
}

impl World {
    async fn new(cfg: Cfg) -> Self {
        let gate = Gate::new();
        let fg = Listener::start(script(gate.clone())).await;

        let adapter =
            build_provider_for_config_with_key("fg", &entry(FG_MODEL, &fg.base_url()), KEY)
                .expect("the adapter builds against its loopback origin");
        adapter.set_discovered_models(vec![
            descriptor(FG_MODEL, 1_000_000),
            descriptor("fg-mini", 100_000),
            descriptor("fg-spoke", 100_000),
        ]);
        let provider: Arc<dyn StreamingProvider> = Arc::new(PanicOn(adapter));
        let router = Arc::new(ProviderRouter::new("fg".to_owned()));
        let registry = Arc::new(ProviderRegistry::new());
        router.register(provider.clone());
        registry.register_arc(provider);
        let info: Arc<dyn ProviderInfoPort> = Arc::new(WorldInfo {
            router: router.clone(),
            registry,
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = Arc::new(rustain::adapters::filesystem::FileSystemStorage::new(
            tmp.path().to_path_buf(),
        )) as Arc<dyn rustain::domain::ports::StoragePort>;
        let security = Arc::new(Yolo) as Arc<dyn SecurityPort>;
        let tools = Arc::new(ChildTools) as Arc<dyn ToolSetPort>;
        let approval = ApprovalRuntime::new(
            1024,
            Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
        );
        let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval.clone(), 1024);
        let (bus, events) = EventBus::new(1024);
        let event_bus = Arc::new(bus);
        let node_tree = Arc::new(NodeTree::new());
        let sandbox = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::Permissive));
        let spool = Arc::new(
            SubagentSpool::new(tmp.path().join("spool"))
                .await
                .expect("spool"),
        );
        let root = CapabilityToken::r1_root(AgentId::root());
        let authority_ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            Arc::new(SystemClock::default()),
        ));
        let authority: Arc<dyn AuthorityProvider> = Arc::new(
            rustain::adapters::authority::InProcessAuthorityProvider::new(authority_ledger.clone()),
        );

        let isolation_starts = Arc::new(AtomicUsize::new(0));
        let stop_gate = StopGate::new();
        let ledger = Arc::new(RecordingLedger::default());
        let mut runner = InProcessSubagentRunner::new(
            router.clone() as Arc<dyn StreamingProvider>,
            storage,
            security,
            tools.clone(),
            approval,
            scheduler,
            event_bus.clone(),
            node_tree.clone(),
            sandbox,
            spool.clone(),
            authority.clone(),
            root.clone(),
        )
        .with_fan_out_caps(cfg.global, cfg.per_parent)
        .with_ledger(ledger.clone());
        if let Some(limits) = cfg.limits {
            let pricing = if limits.priced {
                [FG_MODEL, "fg-mini", "fg-spoke"]
                    .into_iter()
                    .map(|model| {
                        (
                            model.to_owned(),
                            PricingConfig {
                                input_per_million: 1.0,
                                output_per_million: 2.0,
                                cache_creation_per_million: None,
                                cache_read_per_million: None,
                                reasoning_per_million: None,
                            },
                        )
                    })
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
            if let Some(policy) = ChildBudgetPolicy::new(limits.tokens, limits.cost_micros, pricing)
            {
                runner = runner.with_child_budget(policy);
            }
            if let Some(ms) = limits.time_ms {
                runner = runner.with_child_time_limit(Duration::from_millis(ms));
            }
        }
        if matches!(
            cfg.isolation,
            Isolation::CountingFailClosed | Isolation::HoldStop
        ) {
            let factory_tools = tools.clone();
            #[allow(clippy::type_complexity)]
            let factory: Arc<
                dyn Fn(&std::path::Path) -> Result<Arc<dyn ToolSetPort>, SubagentError>
                    + Send
                    + Sync,
            > = Arc::new(move |_path| Ok(factory_tools.clone()));
            runner = runner.with_isolation(
                tmp.path().to_path_buf(),
                Arc::new(CountingIsolation {
                    starts: isolation_starts.clone(),
                    hold: matches!(cfg.isolation, Isolation::HoldStop).then(|| stop_gate.clone()),
                }) as Arc<dyn IsolationProvider>,
                factory,
            );
        }
        let runner = Arc::new(runner);

        let tap = Arc::new(Tap {
            inner: runner as Arc<dyn SubagentRunner>,
            force_non_isolated: matches!(cfg.isolation, Isolation::Off),
            barrier: cfg.launch_barrier.map(|n| Arc::new(Barrier::new(n))),
            state: Arc::new(TapState {
                decisions: parking_lot::Mutex::new(Vec::new()),
                live: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                decided: watch::channel(0_usize).0,
            }),
        });

        let mut subagent = SubagentProvider::new(
            tap.clone() as Arc<dyn SubagentRunner>,
            node_tree,
            Arc::new(tokio::sync::RwLock::new(AgentRegistry::from_agents(vec![
                {
                    let mut def = rustain::domain::models::agent::AgentDef::default_worker();
                    def.name = "isolated-worker".to_owned();
                    def.isolated = true;
                    def
                },
            ]))),
            info,
            spool,
        );
        if cfg.refuse_isolated_direct {
            subagent = subagent.refusing_isolated_direct_tasks();
        }
        if cfg.limits.is_some() {
            subagent = subagent.with_child_accounting();
        }
        let subagent = Arc::new(subagent);
        subagent
            .set_authority(authority.clone(), root.clone())
            .await;

        // The composite adapter is the foreground's toolset, exactly as startup
        // composes it: `task` is a registered subagent capability.
        let cta = Arc::new(CompositeToolsetAdapter::new(
            Arc::new(NoTools) as Arc<dyn ToolSetPort>,
            Vec::new(),
            Vec::new(),
            true,
            None,
            None,
            Some(subagent),
        ));
        let registration = cta
            .capability_registry()
            .register(RegisteredCapability {
                trust: TrustTier::Verified,
                id: CapabilityId {
                    protocol: "subagent".into(),
                    server: String::new(),
                    tool: "task".into(),
                },
                protocol: "subagent".into(),
                provider_id: "subagent".into(),
                name: "task".into(),
                description: "Dispatch a subagent".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "description": {"type": "string"},
                        "prompt": {"type": "string"},
                        "subagent_type": {"type": "string"}
                    },
                    "required": ["description", "prompt"]
                }),
                parallel_safe: true,
            })
            .await
            .expect("register the task capability");

        let clock = Arc::new(MockClock::at_wall_ms(0));
        let (supervisor_bus, supervisor_events) = EventBus::new(16);
        std::mem::forget(supervisor_events);
        let executor = ForkJoinExecutor::new(
            tap.clone() as Arc<dyn SubagentRunner>,
            authority,
            authority_ledger.clone(),
            event_bus,
            Arc::new(SystemClock::default()) as Arc<dyn Clock>,
            root.clone(),
        )
        .with_supervisor(Arc::new(
            Supervisor::new(
                cfg.leaf_slots,
                FORK_JOIN_SPAWN_CAP,
                authority_ledger,
                root,
                clock.clone(),
                Arc::new(supervisor_bus),
            )
            .with_nodes(Arc::new(NodeTree::new())),
        ));

        Self {
            fg,
            gate,
            tap,
            executor,
            cta,
            router,
            isolation_starts,
            stop_gate,
            ledger,
            clock,
            _events: events,
            _registration: registration,
            _tmp: tmp,
        }
    }

    /// One real foreground turn. The scripted model delegates one `task` call
    /// per tag; `session` is the turn's session identity.
    async fn turn(&self, case: &str, tags: &[&str], session: &str) {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let security = Arc::new(Yolo) as Arc<dyn SecurityPort>;
        let tools = self.cta.clone() as Arc<dyn ToolSetPort>;
        let approval = ApprovalRuntime::new(
            16,
            Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
        );
        let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval, 16);
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: FG_MODEL.to_owned(),
            max_tokens: 1024,
            system_prompt: String::new(),
            temperature: None,
            tools: tools.available_tools(),
        };
        let message = Message {
            role: MessageRole::User,
            content: format!("FGMARK-{case} please delegate TAGS={}", tags.join(",")),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        };
        tokio::time::timeout(
            LIMIT,
            run_turn(
                self.router.clone() as Arc<dyn StreamingProvider>,
                vec![message],
                options,
                event_tx,
                security,
                tools,
                scheduler,
                format!("conv-{case}"),
                Arc::new(rustain::adapters::noop::NoOpStorage),
                Conversation::default(),
                None,
                None,
                CancellationToken::new(),
                Arc::new(rustain::adapters::noop::NoOpUsageLedger),
                ResolvedModel {
                    model: FG_MODEL.to_owned(),
                    tier: ModelTier::Flagship,
                    escalation_reason: EscalationReason::None,
                },
                None,
                0,
                None,
                session.to_owned(),
                TurnOrigin::Interactive,
                false,
                None,
                None,
            ),
        )
        .await
        .expect("the foreground turn must finish, not stall");
    }

    /// What the model was told in answer to the delegations of turn `case`.
    fn task_results(&self, case: &str) -> Vec<String> {
        let marker = format!("FGMARK-{case} ");
        self.fg
            .chat()
            .into_iter()
            .rev()
            .find(|c| c.is_foreground() && c.mentions(&marker) && c.has_tool_result())
            .expect("the foreground continued after its tool calls")
            .tool_results()
    }

    /// Re-runs a one-child turn until its child is admitted and answers:
    /// capacity must come back, though not necessarily within the same tick.
    async fn turn_until_answered(&self, label: &str, session: &str) {
        // Bounded by time, not by a round count: a loaded host stretches a round.
        let give_up = tokio::time::Instant::now() + RETRY_WINDOW;
        for attempt in 0.. {
            if tokio::time::Instant::now() >= give_up {
                break;
            }
            let case = format!("{label}{attempt}");
            let tag = format!("{label}T{attempt}");
            self.turn(&case, &[tag.as_str()], session).await;
            let results = self.task_results(&case);
            if results.iter().any(|r| r.contains(&format!("ANSWER-{tag}"))) {
                return;
            }
            assert!(
                results.iter().all(|r| r.contains("live-child cap")),
                "a retried child may only be refused by the cap, got {results:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("capacity never returned for {label}");
    }

    /// A flat or nested wave from the root coordinator.
    async fn wave(
        &self,
        spokes: Vec<SpokeSpec>,
        concurrency: usize,
        cancel: CancellationToken,
    ) -> Result<ForkJoinOutcome, OrchestrationError> {
        tokio::time::timeout(
            LIMIT,
            self.executor.run_fork_join_with_cancel(
                ForkJoinRequest {
                    coordinator: AgentId::root(),
                    spokes,
                    wait_policy: WaitPolicy::All,
                    concurrency,
                    session_id: None,
                    groups: Vec::new(),
                },
                cancel,
            ),
        )
        .await
        .expect("the wave must finish, not stall")
    }

    /// Starts a new retry round: the spawn-rate window of the previous one has
    /// expired (a retry loop is not a spawn storm).
    fn next_round(&self) {
        self.clock.advance(Duration::from_secs(2));
    }

    /// Re-runs a wave of `count` leaves until none is refused.
    async fn wave_until_admitted(&self, label: &str, count: usize) {
        // Bounded by time, not by a round count: a loaded host stretches a round.
        let give_up = tokio::time::Instant::now() + RETRY_WINDOW;
        for attempt in 0.. {
            if tokio::time::Instant::now() >= give_up {
                break;
            }
            self.next_round();
            let before = self.tap.decisions().len();
            let spokes = (0..count)
                .map(|i| spoke(&format!("{label}{attempt}x{i}")))
                .collect();
            let outcome = self.wave(spokes, count, CancellationToken::new()).await;
            let fresh = self.tap.decisions()[before..].to_vec();
            if refused_of(&fresh).is_empty() {
                assert_eq!(
                    admitted_of(&fresh).len(),
                    count,
                    "{label}: {fresh:?} {outcome:?}"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("capacity never returned for {label}");
    }

    /// With the provider gate CLOSED, re-runs a wave of `count` leaves until all
    /// are admitted together and every one is held at the provider at once
    /// (observed at the listener and in the live count), then opens the gate.
    async fn occupy_all_slots(&self, label: &str, count: usize) {
        // Bounded by time, not by a round count: a loaded host stretches a round.
        let give_up = tokio::time::Instant::now() + RETRY_WINDOW;
        for attempt in 0.. {
            if tokio::time::Instant::now() >= give_up {
                break;
            }
            self.next_round();
            let before = self.tap.decisions().len();
            let prefix = format!("{label}{attempt}x");
            let spokes: Vec<SpokeSpec> =
                (0..count).map(|i| spoke(&format!("{prefix}{i}"))).collect();
            let cancel = CancellationToken::new();
            let probe = async {
                self.tap.decisions_reach(before + count).await;
                let fresh = self.tap.decisions()[before..].to_vec();
                if !refused_of(&fresh).is_empty() {
                    cancel.cancel();
                    return false;
                }
                tokio::time::timeout(LIMIT, async {
                    while self
                        .fg
                        .child_tags()
                        .iter()
                        .filter(|tag| tag.starts_with(&prefix))
                        .count()
                        < count
                    {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("every replacement child must reach the provider while held");
                assert!(
                    self.tap.live() >= count,
                    "all {count} replacements are live together"
                );
                self.gate.open();
                true
            };
            let (outcome, held) = tokio::join!(self.wave(spokes, count, cancel.clone()), probe);
            let _ = outcome;
            if held {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("capacity never returned for {label}");
    }
}

fn spoke(tag: &str) -> SpokeSpec {
    SpokeSpec {
        id: AgentId::new(),
        label: tag.to_owned(),
        prompt: format!("CHILDMARK-{tag} work"),
        effective_model: "fg-spoke".to_owned(),
        tier: ModelTier::Flagship,
        tools_allow: ToolPolicy::InheritFromParent,
        waits_for: Vec::new(),
        role: SpokeRole::Leaf,
        agent_definition: None,
    }
}

fn spokes(prefix: &str, count: usize) -> Vec<SpokeSpec> {
    (1..=count)
        .map(|i| spoke(&format!("{prefix}{i}")))
        .collect()
}

fn coordinator(tag: &str, grandchildren: Vec<SpokeSpec>) -> SpokeSpec {
    let concurrency = grandchildren.len();
    let mut node = spoke(tag);
    node.role = SpokeRole::Coordinator {
        grandchildren: grandchildren.into_boxed_slice(),
        concurrency,
        wait_policy: WaitPolicy::All,
    };
    node
}

fn failed_spokes(outcome: &ForkJoinOutcome) -> usize {
    outcome
        .spokes
        .iter()
        .filter(|(_, result)| matches!(result, SpokeResult::Failed { .. }))
        .count()
}

/// A refused or failed spoke names no prompt content.
fn assert_failures_carry_no_content(outcome: &ForkJoinOutcome) {
    for (_, result) in &outcome.spokes {
        if let SpokeResult::Failed { reason } = result {
            assert!(
                !reason.contains("CHILDMARK"),
                "content in a reason: {reason}"
            );
        }
    }
}

fn assert_refusals_name_cap_and_attempt(
    refused: &[(String, usize, String)],
    scope: &str,
    limit: usize,
) {
    for (got_scope, got_limit, attempt) in refused {
        assert_eq!((got_scope.as_str(), *got_limit), (scope, limit));
        assert!(attempt.starts_with("fq."), "attempt identity: {attempt}");
    }
    let distinct: BTreeSet<_> = refused.iter().map(|(_, _, attempt)| attempt).collect();
    assert_eq!(
        distinct.len(),
        refused.len(),
        "each refusal names its own attempt"
    );
}

// ───────────────────────── direct capability (model-issued `task`) ─────────────────────────

/// Equality admits, one over refuses, and the refusal reaches the model with
/// cap + attempt and no content. The refused child makes no provider request.
/// Capacity returns once the admitted children end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_global_cap_admits_exactly_the_cap_refuses_one_over_and_capacity_returns() {
    let world = World::new(Cfg::caps(2, 8)).await;

    let ((), (decisions, peak, inflight, requests)) =
        tokio::join!(world.turn("ONE", &["D1", "D2", "D3"], "sess-1"), async {
            world.tap.decisions_reach(3).await;
            let decisions = world.tap.decisions();
            world.gate.reached(admitted_of(&decisions).len()).await;
            let seen = (
                decisions,
                world.tap.peak(),
                world.fg.max_inflight(),
                world.fg.child_requests().len(),
            );
            world.gate.open();
            seen
        });

    assert_eq!(admitted_of(&decisions).len(), 2, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 1, "{decisions:?}");
    assert_eq!((refused[0].0.as_str(), refused[0].1), ("runtime-wide", 2));
    assert!(!refused[0].2.is_empty());
    assert_eq!(peak, 2, "never more than the cap live at once");
    assert_eq!(inflight, 2, "two children were at the provider together");
    assert_eq!(requests, 2, "the refused child made no provider request");

    let results = world.task_results("ONE");
    assert_eq!(results.len(), 3);
    let refusals: Vec<&String> = results
        .iter()
        .filter(|r| r.contains("live-child cap"))
        .collect();
    assert_eq!(refusals.len(), 1, "{results:?}");
    assert!(refusals[0].contains("runtime-wide live-child cap of 2 reached"));
    assert!(
        refusals[0].contains(refused[0].2.as_str()),
        "attempt identity"
    );
    assert!(!refusals[0].contains("CHILDMARK") && !refusals[0].contains("ANSWER"));
    assert_eq!(
        results.iter().filter(|r| r.contains("ANSWER-")).count(),
        2,
        "the admitted siblings progressed to their answers: {results:?}"
    );
    assert_eq!(world.fg.child_tags().len(), 2);

    // The slots come back once the admitted children have ended.
    world.turn_until_answered("BACK", "sess-1").await;
    assert_eq!(world.tap.peak(), 2, "still never above the cap");
}

/// The per-parent bound: three direct calls of one session, one slot each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_per_parent_cap_refuses_the_overflow_of_one_session() {
    let world = World::new(Cfg::caps(8, 1)).await;

    let ((), (decisions, peak, inflight)) =
        tokio::join!(world.turn("PAR", &["P1", "P2", "P3"], "sess-1"), async {
            world.tap.decisions_reach(3).await;
            let decisions = world.tap.decisions();
            world.gate.reached(admitted_of(&decisions).len()).await;
            let seen = (decisions, world.tap.peak(), world.fg.max_inflight());
            world.gate.open();
            seen
        });

    assert_eq!(admitted_of(&decisions).len(), 1, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 2, "{decisions:?}");
    for (scope, limit, attempt) in &refused {
        assert_eq!((scope.as_str(), *limit), ("per-parent", 1));
        assert!(!attempt.is_empty());
    }
    assert_eq!((peak, inflight), (1, 1));
    let results = world.task_results("PAR");
    assert_eq!(
        results
            .iter()
            .filter(|r| r.contains("per-parent live-child cap of 1 reached"))
            .count(),
        2,
        "{results:?}"
    );
    assert_eq!(world.fg.child_requests().len(), 1);
}

/// Zero denies: nothing is admitted, no provider request is made, and the
/// model is told which cap bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_zero_cap_denies_every_launch_with_no_provider_request() {
    for (global, per_parent, scope) in [(0, 8, "runtime-wide"), (8, 0, "per-parent")] {
        let world = World::new(Cfg::caps(global, per_parent)).await;
        world.gate.open();
        world.turn("ZERO", &["Z1", "Z2"], "sess-1").await;

        let decisions = world.tap.decisions();
        assert!(admitted_of(&decisions).is_empty(), "{scope}: {decisions:?}");
        let refused = refused_of(&decisions);
        assert_eq!(refused.len(), 2, "{scope}: {decisions:?}");
        for (got_scope, limit, _) in &refused {
            assert_eq!((got_scope.as_str(), *limit), (scope, 0));
        }
        assert_eq!(world.tap.peak(), 0);
        assert_eq!(
            world.fg.child_requests().len(),
            0,
            "{scope}: a denied child sent no request"
        );
        let results = world.task_results("ZERO");
        assert_eq!(results.len(), 2);
        for result in &results {
            assert!(
                result.contains(&format!("{scope} live-child cap of 0 reached")),
                "{scope}: {result}"
            );
            assert!(!result.contains("ANSWER") && !result.contains("CHILDMARK"));
        }
    }
}

/// Independent roots are not one parent: with one slot per parent, two
/// sessions' direct children must both be admitted. The direct capability
/// derives the parent key without session identity (every direct launch is the
/// session root), so this witnesses the key; it fails while two sessions share
/// one key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_direct_children_are_not_one_parent() {
    let world = World::new(Cfg::caps(8, 1)).await;

    let (_, _, decisions) = tokio::join!(
        world.turn("SESSA", &["SA1"], "sess-a"),
        world.turn("SESSB", &["SB1"], "sess-b"),
        async {
            world.tap.decisions_reach(2).await;
            let decisions = world.tap.decisions();
            world.gate.open();
            decisions
        }
    );

    assert_eq!(
        admitted_of(&decisions).len(),
        2,
        "two independent sessions are two parents, each with its own slot: {decisions:?}"
    );
    assert!(refused_of(&decisions).is_empty(), "{decisions:?}");
    assert_eq!(world.tap.peak(), 2);
}

// ───────────────────────── flat waves ─────────────────────────

/// Equality admits every spoke; with the same cap one more spoke is refused,
/// and the refusal is typed, names the attempt and carries no content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_at_the_cap_admits_every_spoke_and_one_over_is_refused() {
    // Exactly the cap.
    let world = World::new(Cfg::caps(3, 8)).await;
    let (outcome, (decisions, peak, inflight)) = tokio::join!(
        world.wave(spokes("E", 3), 3, CancellationToken::new()),
        async {
            world.tap.decisions_reach(3).await;
            world.gate.reached(3).await;
            let seen = (
                world.tap.decisions(),
                world.tap.peak(),
                world.fg.max_inflight(),
            );
            world.gate.open();
            seen
        }
    );
    outcome.expect("the wave ran");
    assert_eq!(admitted_of(&decisions).len(), 3, "{decisions:?}");
    assert!(refused_of(&decisions).is_empty());
    assert_eq!((peak, inflight), (3, 3));
    assert_eq!(world.fg.child_tags().len(), 3);

    // One over the cap.
    let world = World::new(Cfg::caps(3, 8)).await;
    let (outcome, (decisions, peak, inflight)) = tokio::join!(
        world.wave(spokes("O", 4), 4, CancellationToken::new()),
        async {
            world.tap.decisions_reach(4).await;
            let decisions = world.tap.decisions();
            world.gate.reached(admitted_of(&decisions).len()).await;
            let seen = (decisions, world.tap.peak(), world.fg.max_inflight());
            world.gate.open();
            seen
        }
    );
    let outcome = outcome.expect("the wave ran");
    assert_eq!(admitted_of(&decisions).len(), 3, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 1, "{decisions:?}");
    assert_refusals_name_cap_and_attempt(&refused, "runtime-wide", 3);
    assert_eq!((peak, inflight), (3, 3));
    assert_eq!(
        failed_spokes(&outcome),
        1,
        "only the refused spoke failed: {:?}",
        outcome.spokes
    );
    assert_failures_carry_no_content(&outcome);
    assert_eq!(
        world.fg.child_requests().len(),
        3,
        "no request for the refused spoke"
    );
    assert_eq!(world.fg.child_tags().len(), 3);
}

/// A runtime-wide cap below the parents' sum, with two waves racing behind a
/// barrier: exactly the cap is admitted, never more is live, the rest are
/// refused, and every admitted sibling reaches the provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flat_waves_racing_below_the_parent_sum_never_exceed_the_global_cap() {
    // Per-parent 8 each: the parents' sum (6 wanted) exceeds the global 4.
    let world = World::new(Cfg::caps(4, 8).raced(6)).await;
    let (a, b, (decisions, peak, inflight, requests)) = tokio::join!(
        world.wave(spokes("GA", 3), 3, CancellationToken::new()),
        world.wave(spokes("GB", 3), 3, CancellationToken::new()),
        async {
            world.tap.decisions_reach(6).await;
            let decisions = world.tap.decisions();
            world.gate.reached(admitted_of(&decisions).len()).await;
            let seen = (
                decisions,
                world.tap.peak(),
                world.fg.max_inflight(),
                world.fg.child_requests().len(),
            );
            world.gate.open();
            seen
        }
    );
    let (a, b) = (a.expect("wave A ran"), b.expect("wave B ran"));

    assert_eq!(admitted_of(&decisions).len(), 4, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 2, "{decisions:?}");
    assert_refusals_name_cap_and_attempt(&refused, "runtime-wide", 4);
    assert_eq!(peak, 4, "the cap was reached and never exceeded");
    assert_eq!(inflight, 4);
    assert_eq!(requests, 4, "refused spokes made no provider request");
    assert_eq!(failed_spokes(&a) + failed_spokes(&b), 2);
    assert_failures_carry_no_content(&a);
    assert_failures_carry_no_content(&b);
    assert_eq!(world.fg.child_tags().len(), 4);
}

/// A per-parent cap below the global cap: two overlapping waves from one root
/// share ONE per-parent allowance (a fresh wave nonce tells attempts apart, not
/// parents), so of six spokes only the per-parent cap is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_waves_from_one_root_share_one_per_parent_allowance() {
    let world = World::new(Cfg::caps(8, 2).raced(6)).await;
    let (a, b, (decisions, peak, inflight, requests)) = tokio::join!(
        world.wave(spokes("PA", 3), 3, CancellationToken::new()),
        world.wave(spokes("PB", 3), 3, CancellationToken::new()),
        async {
            world.tap.decisions_reach(6).await;
            let decisions = world.tap.decisions();
            world.gate.reached(admitted_of(&decisions).len()).await;
            let seen = (
                decisions,
                world.tap.peak(),
                world.fg.max_inflight(),
                world.fg.child_requests().len(),
            );
            world.gate.open();
            seen
        }
    );
    let (a, b) = (a.expect("wave A ran"), b.expect("wave B ran"));

    assert_eq!(admitted_of(&decisions).len(), 2, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 4, "{decisions:?}");
    assert_refusals_name_cap_and_attempt(&refused, "per-parent", 2);
    assert_eq!((peak, inflight, requests), (2, 2, 2));
    assert_eq!(failed_spokes(&a) + failed_spokes(&b), 4);
}

/// The control for the test above: genuinely distinct parents. Two
/// coordinators with two grandchildren each, at a per-parent cap of 2: each
/// coordinator is its own parent, so all six attempts are admitted at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn distinct_parents_each_get_their_own_per_parent_allowance() {
    let world = World::new(Cfg::caps(8, 2)).await;
    let nested = vec![
        coordinator("DA", spokes("DAG", 2)),
        coordinator("DB", spokes("DBG", 2)),
    ];
    let (outcome, (decisions, peak, inflight)) =
        tokio::join!(world.wave(nested, 2, CancellationToken::new()), async {
            world.tap.decisions_reach(6).await;
            world.gate.reached(4).await;
            let seen = (
                world.tap.decisions(),
                world.tap.peak(),
                world.fg.max_inflight(),
            );
            world.gate.open();
            seen
        });
    let outcome = outcome.expect("the nested wave ran");
    assert_eq!(admitted_of(&decisions).len(), 6, "{decisions:?}");
    assert!(refused_of(&decisions).is_empty(), "{decisions:?}");
    assert_eq!((peak, inflight), (6, 4));
    assert_eq!(failed_spokes(&outcome), 0, "{:?}", outcome.spokes);
}

/// Direct and wave launches share one owner: wave children fill the runtime
/// cap and a model-issued direct call is refused by the same counter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_and_wave_launches_share_one_runtime_wide_cap() {
    let world = World::new(Cfg::caps(2, 8)).await;
    let (outcome, (decisions, results)) = tokio::join!(
        world.wave(spokes("W", 2), 2, CancellationToken::new()),
        async {
            world.tap.decisions_reach(2).await;
            world.gate.reached(2).await;
            world.turn("SHARE", &["DS1"], "sess-1").await;
            let seen = (world.tap.decisions(), world.task_results("SHARE"));
            world.gate.open();
            seen
        }
    );
    outcome.expect("the wave ran");

    assert_eq!(admitted_of(&decisions).len(), 2, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 1, "{decisions:?}");
    assert_eq!((refused[0].0.as_str(), refused[0].1), ("runtime-wide", 2));
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("runtime-wide live-child cap of 2 reached"));
    assert!(results[0].contains(refused[0].2.as_str()));
    assert_eq!(world.tap.peak(), 2);
    assert!(
        !world.fg.child_tags().contains("DS1"),
        "the refused call never ran"
    );
}

// ───────────────────────── nested waves and execution slots ─────────────────────────

/// Execution concurrency one with a waiting coordinator: the coordinator
/// occupies a live slot while its grandchildren run, but never the single
/// leaf execution slot, so the grandchildren run one after another instead of
/// deadlocking.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_coordinator_holds_a_live_slot_but_no_execution_slot() {
    let mut cfg = Cfg::caps(8, 8);
    cfg.leaf_slots = 1;
    let world = World::new(cfg).await;
    let nested = vec![coordinator("C", spokes("NG", 2))];

    let (outcome, (while_one_runs, inflight_mid)) =
        tokio::join!(world.wave(nested, 1, CancellationToken::new()), async {
            // The coordinator and the first grandchild are admitted; the second
            // grandchild waits for the one execution slot and is not launched.
            world.tap.decisions_reach(2).await;
            world.gate.reached(1).await;
            let while_one_runs = world.tap.decisions();
            let inflight_mid = world.fg.max_inflight();
            world.gate.open();
            (while_one_runs, inflight_mid)
        });
    let outcome = outcome.expect("the nested wave ran");

    assert_eq!(
        while_one_runs.len(),
        2,
        "the queued grandchild is not live: {while_one_runs:?}"
    );
    assert_eq!(inflight_mid, 1);
    let decisions = world.tap.decisions();
    assert_eq!(admitted_of(&decisions).len(), 3, "{decisions:?}");
    assert!(refused_of(&decisions).is_empty());
    assert_eq!(
        world.fg.max_inflight(),
        1,
        "one leaf at a time under one execution slot"
    );
    assert_eq!(world.tap.peak(), 2, "coordinator + one leaf live together");
    assert_eq!(world.fg.child_tags().len(), 2, "both grandchildren ran");
    assert_eq!(
        world.fg.child_requests().len(),
        2,
        "the coordinator asked no provider"
    );
    assert_eq!(outcome.spokes.len(), 1);
    assert!(!matches!(outcome.spokes[0].1, SpokeResult::Failed { .. }));
}

/// A nested wave over the cap refuses exactly the overflow; the coordinator
/// and the admitted grandchild progress. Global cap and per-parent cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_wave_over_the_cap_refuses_only_the_overflow_and_siblings_progress() {
    for (cfg, scope, limit) in [
        (Cfg::caps(2, 8), "runtime-wide", 2),
        (Cfg::caps(8, 1), "per-parent", 1),
    ] {
        let world = World::new(cfg).await;
        let nested = vec![coordinator("NC", spokes("NO", 2))];
        let (outcome, (decisions, peak, inflight)) =
            tokio::join!(world.wave(nested, 1, CancellationToken::new()), async {
                // The coordinator, one grandchild, and one refusal.
                world.tap.decisions_reach(3).await;
                let decisions = world.tap.decisions();
                world.gate.reached(1).await;
                let seen = (decisions, world.tap.peak(), world.fg.max_inflight());
                world.gate.open();
                seen
            });
        let outcome = outcome.expect("the nested wave ran");

        assert_eq!(admitted_of(&decisions).len(), 2, "{scope}: {decisions:?}");
        let refused = refused_of(&decisions);
        assert_eq!(refused.len(), 1, "{scope}: {decisions:?}");
        assert_refusals_name_cap_and_attempt(&refused, scope, limit);
        assert_eq!((peak, inflight), (2, 1), "{scope}");
        assert_eq!(
            world.fg.child_requests().len(),
            1,
            "{scope}: only the admitted grandchild reached the provider"
        );
        assert_eq!(outcome.spokes.len(), 1);
        assert_failures_carry_no_content(&outcome);
    }
}

/// A malformed multiplicative wave (3 coordinators x 3 grandchildren, and a
/// flat wave over the spawn cap) is refused before any launch: no verdict, no
/// request, no slot. Afterwards a full wave at the exact cap still fits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_malformed_multiplicative_wave_is_refused_before_any_launch() {
    let world = World::new(Cfg::caps(3, 3)).await;

    let multiplicative = (1..=3)
        .map(|i| coordinator(&format!("MC{i}"), spokes(&format!("MG{i}x"), 3)))
        .collect::<Vec<_>>();
    #[allow(clippy::err_expect)]
    let refused = world
        .wave(multiplicative, 3, CancellationToken::new())
        .await
        .err()
        .expect("3 x (1 + 3) nodes exceed the nested breadth");
    assert!(
        matches!(
            refused,
            OrchestrationError::NestedBreadthExceeded { cap, attempted }
                if cap == MAX_NESTED_BREADTH && attempted == 12
        ),
        "{refused:?}"
    );

    #[allow(clippy::err_expect)]
    let too_wide = world
        .wave(
            spokes("MW", FORK_JOIN_SPAWN_CAP + 1),
            FORK_JOIN_SPAWN_CAP,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("a flat wave over the spawn cap");
    assert!(
        matches!(too_wide, OrchestrationError::SpawnCapExceeded { .. }),
        "{too_wide:?}"
    );

    assert!(world.tap.decisions().is_empty(), "nothing was launched");
    assert_eq!(world.fg.child_requests().len(), 0);
    assert_eq!(world.tap.peak(), 0);

    // Nothing leaked: a wave of exactly the cap is admitted in full.
    let (outcome, (decisions, peak)) = tokio::join!(
        world.wave(spokes("MOK", 3), 3, CancellationToken::new()),
        async {
            world.tap.decisions_reach(3).await;
            world.gate.reached(3).await;
            let seen = (world.tap.decisions(), world.tap.peak());
            world.gate.open();
            seen
        }
    );
    outcome.expect("the wave ran");
    assert_eq!(admitted_of(&decisions).len(), 3, "{decisions:?}");
    assert!(refused_of(&decisions).is_empty());
    assert_eq!(peak, 3);
}

// ───────────────────────── capacity returns ─────────────────────────

/// After a refusal: the refused launch held nothing, and once the admitted
/// children end the full cap is available again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_returns_after_refusal() {
    let world = World::new(Cfg::caps(2, 8)).await;
    let (outcome, refused_wave) = tokio::join!(
        world.wave(spokes("RA", 2), 2, CancellationToken::new()),
        async {
            world.tap.decisions_reach(2).await;
            world.gate.reached(2).await;
            let refused_wave = world
                .wave(spokes("RB", 1), 1, CancellationToken::new())
                .await
                .expect("the refused wave still reports");
            world.gate.open();
            refused_wave
        }
    );
    outcome.expect("the first wave ran");

    let decisions = world.tap.decisions();
    assert_eq!(admitted_of(&decisions).len(), 2, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 1, "{decisions:?}");
    assert_refusals_name_cap_and_attempt(&refused, "runtime-wide", 2);
    assert_eq!(failed_spokes(&refused_wave), 1);
    assert_eq!(
        world.fg.child_requests().len(),
        2,
        "the refused spoke sent nothing"
    );

    world.wave_until_admitted("RC", 2).await;
    assert_eq!(world.tap.peak(), 2);
}

/// After a cancel: the provider stays blocked until cancellation is observed
/// (the gate is never opened), both children end `Cancelled`, and replacement
/// children then occupy both slots at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_returns_after_cancel() {
    let world = World::new(Cfg::caps(2, 8)).await;
    let cancel = CancellationToken::new();
    let (outcome, ()) = tokio::join!(world.wave(spokes("CA", 2), 2, cancel.clone()), async {
        world.tap.decisions_reach(2).await;
        world.gate.reached(2).await;
        cancel.cancel();
    });
    let outcome = outcome.expect("the cancelled wave reports");
    assert_eq!(outcome.spokes.len(), 2);
    assert!(
        outcome
            .spokes
            .iter()
            .all(|(_, result)| matches!(result, SpokeResult::Cancelled)),
        "cancellation, not completion, ended both children: {:?}",
        outcome.spokes
    );
    assert_eq!(admitted_of(&world.tap.decisions()).len(), 2);

    world.occupy_all_slots("CB", 2).await;
    assert_eq!(world.tap.peak(), 2);
}

/// The live slot spans teardown: while a finished child's workspace removal is
/// held, the cap-1 runtime still counts it, so the next launch is refused with
/// no workspace allocated; once removal ends, capacity returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_live_slot_is_held_until_workspace_teardown_finishes() {
    let mut cfg = Cfg::caps(1, 1);
    cfg.isolation = Isolation::HoldStop;
    let world = World::new(cfg).await;
    world.gate.open();

    let (first, (second, starts_during, decisions)) = tokio::join!(
        world.wave(spokes("TD", 1), 1, CancellationToken::new()),
        async {
            world.stop_gate.entered().await;
            let second = world
                .wave(spokes("TE", 1), 1, CancellationToken::new())
                .await
                .expect("the refused wave reports");
            let seen = (
                second,
                world.isolation_starts.load(Ordering::SeqCst),
                world.tap.decisions(),
            );
            world.stop_gate.release();
            seen
        }
    );
    first.expect("the first wave ran");

    assert_eq!(admitted_of(&decisions).len(), 1, "{decisions:?}");
    let refused = refused_of(&decisions);
    assert_eq!(refused.len(), 1, "{decisions:?}");
    assert_refusals_name_cap_and_attempt(&refused, "runtime-wide", 1);
    assert_eq!(failed_spokes(&second), 1);
    assert_eq!(starts_during, 1, "the refused child allocated no workspace");
    assert_eq!(world.fg.child_requests().len(), 1, "and made no request");

    world.wave_until_admitted("TF", 1).await;
}

/// After a child panics inside the provider call: the slot is released and the
/// single-slot cap admits the next child.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_returns_after_a_child_panic() {
    let world = World::new(Cfg::caps(1, 1)).await;
    world.gate.open();
    let mut panicking = spoke("PN1");
    panicking.prompt = "CHILDMARK-PN1 PANICMARK".to_owned();
    let outcome = world
        .wave(vec![panicking], 1, CancellationToken::new())
        .await
        .expect("the wave reports the failed child");
    assert_eq!(admitted_of(&world.tap.decisions()).len(), 1);
    assert_eq!(outcome.spokes.len(), 1);
    assert_eq!(
        world.fg.child_requests().len(),
        0,
        "the panic happened before the request left"
    );

    world.wave_until_admitted("PN", 1).await;
    assert_eq!(world.tap.peak(), 1);
}

/// A launch refused at the cap allocates no workspace; a launch that fails
/// after admission (its workspace refuses) frees the slot at once, so a
/// single-slot cap runs three failing launches back to back with no refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_launches_allocate_no_workspace_and_failed_launches_return_capacity() {
    let mut cfg = Cfg::caps(0, 8);
    cfg.isolation = Isolation::CountingFailClosed;
    let world = World::new(cfg).await;
    let outcome = world
        .wave(spokes("IZ", 3), 3, CancellationToken::new())
        .await
        .expect("the wave reports");
    let decisions = world.tap.decisions();
    assert_eq!(refused_of(&decisions).len(), 3, "{decisions:?}");
    assert_eq!(
        world.isolation_starts.load(Ordering::SeqCst),
        0,
        "a refused child allocated no workspace"
    );
    assert_eq!(world.fg.child_requests().len(), 0);
    assert_eq!(failed_spokes(&outcome), 3);

    let mut cfg = Cfg::caps(1, 1);
    cfg.isolation = Isolation::CountingFailClosed;
    let world = World::new(cfg).await;
    let outcome = world
        .wave(spokes("IF", 3), 1, CancellationToken::new())
        .await
        .expect("the wave reports");
    let decisions = world.tap.decisions();
    assert!(refused_of(&decisions).is_empty(), "{decisions:?}");
    assert_eq!(
        failed_launches_of(&decisions),
        3,
        "every admitted child reached its workspace and failed: {decisions:?}"
    );
    assert_eq!(
        world.isolation_starts.load(Ordering::SeqCst),
        3,
        "each admitted launch allocated exactly once"
    );
    assert_eq!(world.fg.child_requests().len(), 0);
    assert_eq!(failed_spokes(&outcome), 3);
}

// ───────────────────── AC5/AC6: per-child allowance and accounting ─────────────────────
//
// A child spends from its own configured allowance. Every provider request is
// reserved first (input ceiling + the request's 4096-token output maximum on the
// route that serves it) and settled with the row the operation writes, so the
// scenarios below are pinned by the unambiguous orders of magnitude: a 6 000
// token allowance covers ONE reservation (~4.2k) but never two while the first is
// still charged in full, and covers any number once usage settles back to the
// measured 18 tokens.

/// What the foreground's `task` call told the model, for the single delegation.
fn only_task_result(world: &World, case: &str) -> String {
    let results = world.task_results(case);
    assert_eq!(results.len(), 1, "one delegation: {results:?}");
    results[0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac5_ac6_observed_usage_settles_each_operation_and_a_tool_round_fits() {
    let world = World::new(Cfg::caps(8, 8).metered(Limits::tokens(6_000))).await;
    world.gate.open();
    world.turn("ok", &["TOOLA"], "session-one").await;

    let result = only_task_result(&world, "ok");
    assert!(
        result.contains("ANSWER-TOOLA"),
        "the child answered: {result}"
    );
    assert_eq!(
        world.fg.child_requests().len(),
        2,
        "two dispatched operations: the tool round and the answer"
    );
    let rows = world.ledger.rows.lock().clone();
    assert_eq!(
        rows.len(),
        2,
        "one ledger row per dispatched operation: {rows:?}"
    );
    let child = rows[0].child.as_ref().expect("the row names its child");
    assert_eq!(
        rows.iter()
            .map(|row| row
                .child
                .as_ref()
                .map(|c| (c.child_id.clone(), c.operation)))
            .collect::<Vec<_>>(),
        vec![
            Some((child.child_id.clone(), 1)),
            Some((child.child_id.clone(), 2))
        ],
        "operations of one child attempt, numbered in order"
    );
    for row in &rows {
        assert_eq!(row.provider_id, "fg");
        assert_eq!(
            row.provenance,
            Some(rustain::domain::models::UsageProvenance::Observed)
        );
        assert_eq!((row.usage.tokens_in, row.usage.tokens_out), USUAL_USAGE);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac5_ac6_unknown_usage_is_charged_in_full_and_the_next_request_is_never_sent() {
    let world = World::new(Cfg::caps(8, 8).metered(Limits::tokens(6_000))).await;
    world.gate.open();
    world.turn("unk", &["UNKA"], "session-one").await;

    assert_eq!(
        world.fg.child_requests().len(),
        1,
        "the second operation made no wire request: unknown usage freed no budget"
    );
    let result = only_task_result(&world, "unk");
    assert!(
        result.contains("token allowance of 6000") && result.contains("not sent"),
        "the stop names the limiting dimension and that nothing was sent: {result}"
    );
    assert!(
        result.contains("attempt "),
        "the stop identifies the child attempt: {result}"
    );
    let rows = world.ledger.rows.lock().clone();
    assert_eq!(
        rows.len(),
        1,
        "only the dispatched operation has a row: {rows:?}"
    );
    assert_eq!(
        rows[0].provenance,
        Some(rustain::domain::models::UsageProvenance::Unknown),
        "missing usage is recorded as unknown, never as zero measured"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac5_a_request_that_cannot_fit_the_allowance_is_never_sent() {
    let world = World::new(Cfg::caps(8, 8).metered(Limits::tokens(1_000))).await;
    world.gate.open();
    world.turn("tiny", &["A"], "session-one").await;

    assert_eq!(
        world.fg.child_requests().len(),
        0,
        "no billable request started"
    );
    let result = only_task_result(&world, "tiny");
    assert!(
        result.contains("token allowance of 1000"),
        "limiting dimension named: {result}"
    );
    assert!(
        world.ledger.rows.lock().is_empty(),
        "a refused pre-dispatch operation writes no observed row"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac5_cost_allowance_needs_a_price_for_the_serving_route_and_a_fitting_reservation() {
    // Unpriced route: no price means no budget, never a free call.
    let unpriced = Limits {
        tokens: None,
        cost_micros: Some(1_000_000),
        priced: false,
        time_ms: None,
    };
    let world = World::new(Cfg::caps(8, 8).metered(unpriced)).await;
    world.gate.open();
    world.turn("np", &["A"], "session-one").await;
    assert_eq!(world.fg.child_requests().len(), 0);
    assert!(
        only_task_result(&world, "np").contains("cost"),
        "dimension named"
    );

    // Priced at 1 and 2 USD per million: one request reserves ~4096*2 + ~input
    // micro-dollars (~8.3k), so 5 000 refuses and 20 000 serves and settles.
    let too_small = Limits {
        cost_micros: Some(5_000),
        priced: true,
        ..unpriced
    };
    let world = World::new(Cfg::caps(8, 8).metered(too_small)).await;
    world.gate.open();
    world.turn("small", &["A"], "session-one").await;
    assert_eq!(world.fg.child_requests().len(), 0);
    assert!(only_task_result(&world, "small").contains("cost allowance of 5000"));

    let fits = Limits {
        cost_micros: Some(20_000),
        priced: true,
        ..unpriced
    };
    let world = World::new(Cfg::caps(8, 8).metered(fits)).await;
    world.gate.open();
    world.turn("fit", &["A"], "session-one").await;
    assert!(only_task_result(&world, "fit").contains("ANSWER-A"));
    assert_eq!(world.ledger.rows.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac6_two_children_with_distinct_usage_get_one_attributed_row_each() {
    let world = World::new(Cfg::caps(8, 8).metered(Limits::tokens(50_000))).await;
    world.gate.open();
    world.turn("two", &["SMALL", "BIGONE"], "session-one").await;

    let requests = world.fg.child_requests().len();
    let rows = world.ledger.rows.lock().clone();
    assert_eq!(requests, 2, "one operation per child");
    assert_eq!(
        rows.len(),
        requests,
        "once per dispatched operation: {rows:?}"
    );
    let mut by_usage: Vec<(String, (u32, u32))> = rows
        .iter()
        .map(|row| {
            (
                row.child.as_ref().expect("attributed").child_id.clone(),
                (row.usage.tokens_in, row.usage.tokens_out),
            )
        })
        .collect();
    by_usage.sort_by_key(|(_, usage)| *usage);
    assert_eq!(
        by_usage.iter().map(|(_, usage)| *usage).collect::<Vec<_>>(),
        vec![USUAL_USAGE, BIG_USAGE],
        "each child's own counters"
    );
    assert_ne!(by_usage[0].0, by_usage[1].0, "distinct child attempts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac6_an_interrupted_operation_is_recorded_unknown_and_the_deadline_stops_the_child() {
    // The reply is held open (the gate stays closed): only the child's deadline
    // can end it, and the interrupted operation's usage was never established.
    let limits = Limits {
        time_ms: Some(300),
        ..Limits::tokens(50_000)
    };
    let world = World::new(Cfg::caps(8, 8).metered(limits)).await;
    world.turn("held", &["A"], "session-one").await;

    let rows = world.ledger.rows.lock().clone();
    assert_eq!(
        rows.len(),
        1,
        "the interrupted operation settled once: {rows:?}"
    );
    assert_eq!(
        rows[0].provenance,
        Some(rustain::domain::models::UsageProvenance::Unknown),
        "interrupted usage is unknown, not zero and not the full reply"
    );
    assert!(rows[0].child.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac5_ac6_without_a_configured_allowance_children_run_exactly_as_before() {
    let world = World::new(Cfg::caps(8, 8)).await;
    world.gate.open();
    world.turn("plain", &["A"], "session-one").await;
    assert!(only_task_result(&world, "plain").contains("ANSWER-A"));
    assert!(
        world.ledger.rows.lock().is_empty(),
        "unconfigured: no child row, no route pinned"
    );
}

/// AC1 contract (D-93): with worktree isolation selected, a model-issued direct
/// `task` for an isolated agent is refused before any resource is allocated or
/// any provider request is made; a non-isolated direct task still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_a_direct_isolated_task_is_refused_under_worktree_isolation() {
    let mut cfg = Cfg::caps(8, 8);
    cfg.refuse_isolated_direct = true;
    cfg.isolation = Isolation::CountingFailClosed;
    let world = World::new(cfg).await;
    world.gate.open();
    world.turn("iso", &["ISOA"], "session-one").await;
    let result = only_task_result(&world, "iso");
    assert!(
        result.contains("Isolated direct tasks are unavailable with worktree isolation"),
        "{result}"
    );
    assert_eq!(world.fg.child_requests().len(), 0, "no provider request");
    assert!(world.tap.decisions().is_empty(), "no launch was attempted");
    assert_eq!(
        world.isolation_starts.load(Ordering::SeqCst),
        0,
        "no workspace allocated"
    );

    world.turn("plain", &["B"], "session-one").await;
    assert!(
        only_task_result(&world, "plain").contains("ANSWER-B"),
        "a non-isolated direct task still runs"
    );
}

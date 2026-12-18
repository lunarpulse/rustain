#![cfg(all(feature = "openai", feature = "mcp"))]
//! Story 23.6 — model per agent role, witnessed through real child launches
//! (plan `## Verification` item 3; AC4, AC5, AC7 and the child half of AC2/AC3/AC6).
//!
//! Front door: a real foreground turn (`run_turn`) whose provider is a real
//! `ProviderRouter` over real OpenAI-compatible adapters built by the production
//! `provider_factory`, each pointed at its own scripted **loopback listener**
//! (no network beyond 127.0.0.1, no hosted credential, distinct non-secret key
//! canaries). The scripted foreground model emits real `task` tool calls; they
//! travel through the real `ToolScheduler`, `CompositeToolsetAdapter`,
//! `SubagentProvider` (`child_route`), `InProcessSubagentRunner` and the real
//! `ChildRouting` / `AttemptReceipt`. Nothing here calls a routing policy
//! function: every verdict is read at a listener (request count, wire model,
//! auth header, tool list, message pairing) or from the usage ledger rows.
//!
//! Children are told apart from the foreground by synthetic prompt markers
//! (`FGMARK-*` vs `CHILDMARK-*`) and by model/endpoint, never by call order.
//!
//! Covered here:
//! * a role-mapped search worker goes to the cheap provider/model while the
//!   foreground keeps its own; an unmapped worker, an unknown definition (even
//!   one with a role entry of that name), a worker whose *description* is the
//!   role name and an explicitly pinned definition do NOT (AC4);
//! * two roles in flight at once each reach their own listener (rendezvous
//!   barrier across both listeners, so the overlap is proved, not assumed);
//! * a denied tool is absent from every child request on every route, with a
//!   control that an unrestricted child does see it (AC4/AC6);
//! * the destination's window, not the selected/foreground window, governs the
//!   child budget: a boundary one token apart, plus an oversized prompt that is
//!   refused with zero requests at the small window and accepted unrouted (AC5);
//! * child failover A to B writes one real receipt per admitted attempt and no
//!   estimated `subagent` row; a terminal failure sends nothing to B; with a
//!   daily limit configured the child gets no alternatives (AC2/AC6/AC7);
//! * `ChangeModel` on a routed child is ignored, with an unrouted control;
//! * real fork/join and nested coordinator launches keep their explicit spoke
//!   model and are never captured by a label that equals a role name.
//!
//! Not coverable from here (see the final report of the story build): the
//! foreground TUI dispatch window / skill-catalog cap (`LocalTurnDriver`) has no
//! child analogue, and fork/join spokes have no definition identity, so a role
//! map cannot apply to them (asserted as "preserved", not as "routed").

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Barrier, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use futures::stream::BoxStream;
use rustain::adapters::agent_registry::AgentRegistry;
use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use rustain::adapters::provider::{ProviderRegistry, ProviderRouter};
use rustain::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use rustain::domain::clock::{Clock, MockClock, SystemClock};
use rustain::domain::errors::{PermissionError, StorageError, ToolError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::agent::AgentDef;
use rustain::domain::models::capability_registry::{RegisterHandle, RegisteredCapability};
use rustain::domain::models::failover::{FailoverRouteConfig, SWITCH_NOTICE_PREFIX};
use rustain::domain::models::orchestration::{
    FORK_JOIN_SPAWN_CAP, SpokeRole, SpokeSpec, WaitPolicy,
};
use rustain::domain::models::{
    AgentId, AgentLaunchSpec, CapabilityId, CapabilityToken, CompletionOptions, Conversation,
    DelegationRestrictions, EscalationReason, FailoverConfig, FileOperation, Message, MessageRole,
    ModelCapability, ModelDescriptor, ModelTarget, ModelTier, NodeState, Op, PathAccessType,
    PermissionMode, ProviderConfig, ProviderDescriptor, SandboxPolicy, TaskHandle, ToolDefinition,
    ToolPolicy, ToolResult, TrustTier, TurnOrigin, UsageLedgerEntry, UsageProvenance,
};
use rustain::domain::ports::{
    AuthorityProvider, ForkJoinRequest, LedgerReadMode, Orchestrator, ProviderInfoPort,
    SecurityPort, StreamingProvider, SubagentRunner, ToolSetPort, UsageLedgerPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::launch_spec_builder::LaunchSpecBuilder;
use rustain::domain::services::model_router::ResolvedModel;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::orchestrator::ForkJoinExecutor;
use rustain::infrastructure::provider_factory::build_provider_for_config_with_key;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::runtime::turn::run_turn;
use rustain::infrastructure::subagent::{NodeTree, SubagentSpool};

/// Hard cap on every wait; nothing here synchronises on a sleep.
const LIMIT: Duration = Duration::from_secs(30);

const KEY_FG: &str = "KEY-FG-236-CANARY";
const KEY_CHEAP: &str = "KEY-CHEAP-236-CANARY";
const KEY_CHEAP2: &str = "KEY-CHEAP2-236-CANARY";
const UPSTREAM_SENTINEL: &str = "UPSTREAM-BODY-SENTINEL-236";

const FG_MODEL: &str = "fg-frontier";
/// The model the tier router derives for a child from the foreground's catalogue.
const FG_DEFAULT_CHILD_MODEL: &str = "fg-mini";
const CHEAP_MODEL: &str = "cheap-m1";
const CHEAP2_MODEL: &str = "cheap2-m1";
const CHEAP_WINDOW: u32 = 30_000;

// ───────────────────────── scripted loopback listener ─────────────────────────

/// One request as a listener captured it.
#[derive(Clone, Debug)]
struct Captured {
    path: String,
    authorization: Option<String>,
    raw: String,
    json: Value,
}

impl Captured {
    fn model(&self) -> String {
        self.json["model"].as_str().unwrap_or_default().to_owned()
    }

    fn tool_names(&self) -> Vec<String> {
        self.json["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn mentions(&self, marker: &str) -> bool {
        self.raw.contains(marker)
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

    /// Every assistant `tool_calls` id has its `tool` message and vice versa.
    fn paired(&self) -> bool {
        let mut calls = BTreeSet::new();
        let mut results = BTreeSet::new();
        for message in self.messages() {
            if let Some(list) = message["tool_calls"].as_array() {
                for call in list {
                    if let Some(id) = call["id"].as_str() {
                        calls.insert(id.to_owned());
                    }
                }
            }
            if message["role"] == "tool"
                && let Some(id) = message["tool_call_id"].as_str()
            {
                results.insert(id.to_owned());
            }
        }
        !calls.is_empty() && calls == results
    }

    fn is_foreground(&self) -> bool {
        self.mentions("FGMARK")
    }
}

/// Held between the first and the last byte of a streamed reply.
struct Hold {
    reached: Semaphore,
    release: Semaphore,
}

impl Hold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }

    /// Resolves once the listener has written the head of the held reply.
    async fn reached(&self) {
        tokio::time::timeout(LIMIT, self.reached.acquire())
            .await
            .expect("the held reply must be reached")
            .expect("hold closed")
            .forget();
    }

    fn release(&self) {
        self.release.add_permits(1);
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    head: String,
    tail: String,
    hold: Option<Arc<Hold>>,
    rendezvous: Option<Arc<Barrier>>,
}

fn frame(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn usage_event() -> Value {
    json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 7}})
}

fn tool_event(calls: &[(&str, &str, &str)]) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({"index": index, "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments}})
        })
        .collect();
    json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}, "finish_reason": "tool_calls"}]})
}

impl Reply {
    fn sse(events: &[Value]) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            head: format!("{}data: [DONE]\n\n", frame(events)),
            tail: String::new(),
            hold: None,
            rendezvous: None,
        }
    }

    fn text(text: &str) -> Self {
        Self::sse(&[
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]}),
            usage_event(),
        ])
    }

    fn tools(calls: &[(&str, &str, &str)]) -> Self {
        Self::sse(&[tool_event(calls), usage_event()])
    }

    fn status(code: u16, body: Value) -> Self {
        Self {
            status: code,
            content_type: "application/json",
            head: body.to_string(),
            tail: String::new(),
            hold: None,
            rendezvous: None,
        }
    }

    /// A reply whose second half is withheld until the test releases `hold`.
    fn held(first: &[Value], rest: &[Value], hold: &Arc<Hold>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            head: frame(first),
            tail: format!("{}data: [DONE]\n\n", frame(rest)),
            hold: Some(hold.clone()),
            rendezvous: None,
        }
    }

    /// Nothing is written until every party of `barrier` has a request in flight.
    fn rendezvous(mut self, barrier: &Arc<Barrier>) -> Self {
        self.rendezvous = Some(barrier.clone());
        self
    }
}

type Handler = Arc<dyn Fn(&Captured) -> Reply + Send + Sync>;

struct ListenerState {
    chat: parking_lot::Mutex<Vec<Captured>>,
    other: AtomicUsize,
    handler: Handler,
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
            other: AtomicUsize::new(0),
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

    fn count(&self) -> usize {
        self.state.chat.lock().len()
    }

    /// Requests that were not a chat completion (probes, discovery).
    fn strays(&self) -> usize {
        self.state.other.load(Ordering::SeqCst)
    }

    /// The children's requests that carry `marker`. A foreground request that
    /// merely echoes the delegation arguments is not a child request.
    fn with_marker(&self, marker: &str) -> Vec<Captured> {
        self.chat()
            .into_iter()
            .filter(|c| !c.is_foreground() && c.mentions(marker))
            .collect()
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
    let mut authorization = None;
    let mut length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "authorization" => authorization = Some(value.trim().to_owned()),
            "content-length" => length = value.trim().parse().unwrap_or(0),
            _ => {}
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
    Some(Captured {
        path,
        authorization,
        raw,
        json,
    })
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        503 => "Service Unavailable",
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
    let is_chat = request.path.ends_with("/chat/completions");
    let reply = if is_chat {
        state.chat.lock().push(request.clone());
        (state.handler)(&request)
    } else {
        state.other.fetch_add(1, Ordering::SeqCst);
        Reply::status(404, json!({"error": {"message": "no such route"}}))
    };
    if let Some(barrier) = &reply.rendezvous {
        barrier.wait().await;
    }
    let status = reply.status;
    match &reply.hold {
        None => {
            let body = format!("{}{}", reply.head, reply.tail);
            let response = format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                reason(status),
                reply.content_type,
                body.len(),
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Some(hold) => {
            let headers = format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: {}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                reason(status),
                reply.content_type,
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

// ───────────────────────── scripts ─────────────────────────

fn unscripted() -> Reply {
    Reply::status(400, json!({"error": {"message": "unscripted request"}}))
}

/// `(id, "task", arguments)` for one scripted foreground delegation.
fn task_call(
    id: &str,
    subagent_type: Option<&str>,
    description: &str,
    prompt: &str,
) -> (String, String, String) {
    let mut input = json!({"description": description, "prompt": prompt});
    if let Some(kind) = subagent_type {
        input["subagent_type"] = json!(kind);
    }
    (id.to_owned(), "task".to_owned(), input.to_string())
}

/// A child's script: one `Read` call, then its tagged answer.
fn child_reply(request: &Captured, tag: &str) -> Reply {
    if request.has_tool_result() {
        Reply::text(&format!("ANSWER-{tag}"))
    } else {
        let id = format!("call-read-{tag}");
        Reply::tools(&[(id.as_str(), "Read", r#"{"file_path":"a.txt"}"#)])
    }
}

fn answers(request: &Captured, tags: &[&str]) -> Option<Reply> {
    tags.iter()
        .find(|tag| request.mentions(&format!("CHILDMARK-{tag}")))
        .map(|tag| child_reply(request, tag))
}

/// The foreground model: delegates once, then answers. Children of the given
/// tags are answered when they happen to reach this listener.
fn foreground_script(
    calls: Vec<(String, String, String)>,
    child_tags: &'static [&'static str],
) -> Handler {
    Arc::new(move |request: &Captured| {
        if request.is_foreground() {
            if request.has_tool_result() {
                Reply::text("FG-FINAL")
            } else {
                let borrowed: Vec<(&str, &str, &str)> = calls
                    .iter()
                    .map(|(id, name, args)| (id.as_str(), name.as_str(), args.as_str()))
                    .collect();
                Reply::tools(&borrowed)
            }
        } else {
            answers(request, child_tags).unwrap_or_else(unscripted)
        }
    })
}

fn child_script(tags: &'static [&'static str]) -> Handler {
    Arc::new(move |request: &Captured| answers(request, tags).unwrap_or_else(unscripted))
}

fn unreachable_script() -> Handler {
    Arc::new(|_: &Captured| unscripted())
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

/// What every child can use: three tools, one of which a definition denies.
struct ChildTools {
    executed: parking_lot::Mutex<Vec<String>>,
}

#[async_trait]
impl ToolSetPort for ChildTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        ["Read", "Grep", "Bash"]
            .iter()
            .map(|name| ToolDefinition {
                name: (*name).to_owned(),
                description: format!("{name} tool"),
                input_schema: json!({"type": "object", "properties": {}}),
                parallel_safe: true,
            })
            .collect()
    }
    async fn execute(
        &self,
        tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        self.executed.lock().push(tool_name.to_owned());
        Ok(ToolResult {
            tool_use_id: String::new(),
            content: "READ-CANARY".to_owned(),
            is_error: false,
            images: Vec::new(),
        })
    }
}

/// The real usage-ledger port, in memory so the rows can be read back.
#[derive(Default)]
struct Rows {
    rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
}

impl Rows {
    /// `(provider, model, provenance)` of every row, order-insensitive.
    fn shape(&self) -> BTreeMap<(String, String, Option<String>), usize> {
        let mut shape = BTreeMap::new();
        for row in self.rows.lock().iter() {
            let provenance = row.provenance.map(|p| format!("{p:?}"));
            *shape
                .entry((row.provider_id.clone(), row.model.clone(), provenance))
                .or_insert(0) += 1;
        }
        shape
    }

    fn count(&self, provider: &str, model: &str, provenance: Option<UsageProvenance>) -> usize {
        let provenance = provenance.map(|p| format!("{p:?}"));
        self.shape()
            .get(&(provider.to_owned(), model.to_owned(), provenance))
            .copied()
            .unwrap_or(0)
    }

    fn for_provider(&self, provider: &str) -> usize {
        self.rows
            .lock()
            .iter()
            .filter(|row| row.provider_id == provider)
            .count()
    }

    fn total(&self) -> usize {
        self.rows.lock().len()
    }
}

#[async_trait]
impl UsageLedgerPort for Rows {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        self.rows.lock().push(entry);
        Ok(())
    }
    async fn read_session(&self, session_id: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self
            .rows
            .lock()
            .iter()
            .filter(|row| row.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn read_since(
        &self,
        _since_unix_ms: i64,
        _mode: LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.rows.lock().clone())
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

/// Records every spec the fork/join executor builds and hands it to the real
/// runner. The only change is `isolated = false`: the copy-on-write backend is
/// not under test, and an isolated launch without one is refused before any
/// request. Model, route and tool policy pass through untouched.
struct SpecTap {
    inner: Arc<dyn SubagentRunner>,
    specs: Arc<parking_lot::Mutex<Vec<AgentLaunchSpec>>>,
}

#[async_trait]
impl SubagentRunner for SpecTap {
    async fn launch(
        &self,
        mut spec: AgentLaunchSpec,
        cancel: CancellationToken,
        parent: Option<&TaskHandle>,
        agent_id: AgentId,
    ) -> Result<TaskHandle, rustain::domain::models::SubagentError> {
        self.specs.lock().push(spec.clone());
        spec.isolated = false;
        self.inner.launch(spec, cancel, parent, agent_id).await
    }
}

// ───────────────────────── the world ─────────────────────────

fn descriptor(provider: &str, model: &str, window: u32) -> ModelDescriptor {
    ModelDescriptor {
        model_id: model.to_owned(),
        display_name: model.to_owned(),
        provider_id: provider.to_owned(),
        context_window: window,
        capabilities: HashSet::from([ModelCapability::ToolUse]),
        pricing_tier: None,
        stale: false,
        wire_model_id: None,
        reasoning: None,
    }
}

fn entry(id: &str, model: &str, base_url: &str) -> ProviderConfig {
    ProviderConfig {
        provider_id: id.to_owned(),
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

fn agent(name: &str, description: &str, deny_bash: bool, model: Option<&str>) -> AgentDef {
    AgentDef {
        name: name.to_owned(),
        description: description.to_owned(),
        file: std::path::PathBuf::new(),
        allowed_tools: None,
        exclude_tools: deny_bash.then(|| vec!["Bash".to_owned()]),
        model: model.map(str::to_owned),
        isolated: false,
        effort: None,
    }
}

fn routes(roles: &[(&str, &str, &str)], routes: Vec<FailoverRouteConfig>) -> FailoverConfig {
    FailoverConfig {
        roles: roles
            .iter()
            .map(|(role, provider, model)| {
                ((*role).to_owned(), ModelTarget::new(*provider, *model))
            })
            .collect(),
        routes,
    }
}

/// `search` runs on the cheap provider; `ghost` and `pinned` carry role entries
/// that must never apply (unknown definition, explicit model).
fn role_map() -> FailoverConfig {
    routes(
        &[
            ("search", "cheap", CHEAP_MODEL),
            ("ghost", "cheap", CHEAP_MODEL),
            ("pinned", "cheap", CHEAP_MODEL),
        ],
        Vec::new(),
    )
}

fn search_to_cheap2_route() -> Vec<FailoverRouteConfig> {
    vec![FailoverRouteConfig {
        provider: "cheap".to_owned(),
        model: CHEAP_MODEL.to_owned(),
        alternatives: vec![ModelTarget::new("cheap2", CHEAP2_MODEL)],
    }]
}

struct Scripts {
    fg: Handler,
    cheap: Handler,
    cheap2: Handler,
}

struct World {
    fg: Listener,
    cheap: Listener,
    cheap2: Listener,
    cta: Arc<CompositeToolsetAdapter>,
    provider: Arc<SubagentProvider>,
    runner: Arc<InProcessSubagentRunner>,
    child_tools: Arc<ChildTools>,
    rows: Arc<Rows>,
    events: parking_lot::Mutex<mpsc::UnboundedReceiver<AppEvent>>,
    event_bus: Arc<EventBus>,
    router: Arc<ProviderRouter>,
    authority: Arc<dyn AuthorityProvider>,
    authority_ledger: Arc<AuthorityLedger>,
    root: CapabilityToken,
    defs: Vec<AgentDef>,
    _registration: RegisterHandle,
    _tmp: tempfile::TempDir,
}

impl World {
    async fn new(config: FailoverConfig, spend_capped: bool, scripts: Scripts) -> Self {
        Self::with_windows(config, spend_capped, scripts, Windows::default()).await
    }

    async fn with_windows(
        config: FailoverConfig,
        spend_capped: bool,
        scripts: Scripts,
        windows: Windows,
    ) -> Self {
        let fg = Listener::start(scripts.fg).await;
        let cheap = Listener::start(scripts.cheap).await;
        let cheap2 = Listener::start(scripts.cheap2).await;

        // Real adapters from the production factory, each with its own origin
        // and its own key; catalogues stand in for model discovery.
        let build = |id: &str,
                     model: &str,
                     listener: &Listener,
                     key: &str,
                     models: Vec<ModelDescriptor>| {
            let provider = build_provider_for_config_with_key(
                id,
                &entry(id, model, &listener.base_url()),
                key,
            )
            .expect("the adapter builds against its loopback origin");
            provider.set_discovered_models(models);
            provider
        };
        let fg_adapter = build(
            "fg",
            FG_MODEL,
            &fg,
            KEY_FG,
            vec![
                descriptor("fg", FG_MODEL, 1_000_000),
                descriptor("fg", FG_DEFAULT_CHILD_MODEL, 100_000),
                descriptor("fg", "fg-pin", 100_000),
                descriptor("fg", "fg-spoke-pin", 100_000),
            ],
        );
        let cheap_adapter = build(
            "cheap",
            CHEAP_MODEL,
            &cheap,
            KEY_CHEAP,
            vec![descriptor("cheap", CHEAP_MODEL, windows.cheap)],
        );
        let cheap2_adapter = match windows.cheap2 {
            Some(window) => build(
                "cheap2",
                CHEAP2_MODEL,
                &cheap2,
                KEY_CHEAP2,
                vec![descriptor("cheap2", CHEAP2_MODEL, window)],
            ),
            // No catalogue entry and no default window: the destination's window
            // is genuinely unknown. Requests still go over the real adapter.
            None => Arc::new(Opaque(build(
                "cheap2",
                CHEAP2_MODEL,
                &cheap2,
                KEY_CHEAP2,
                Vec::new(),
            ))) as Arc<dyn StreamingProvider>,
        };

        let router = Arc::new(ProviderRouter::new("fg".to_owned()));
        let registry = Arc::new(ProviderRegistry::new());
        for adapter in [&fg_adapter, &cheap_adapter, &cheap2_adapter] {
            router.register(adapter.clone());
            registry.register_arc(adapter.clone());
        }
        let info: Arc<dyn ProviderInfoPort> = Arc::new(WorldInfo {
            router: router.clone(),
            registry,
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = Arc::new(rustain::adapters::filesystem::FileSystemStorage::new(
            tmp.path().to_path_buf(),
        )) as Arc<dyn rustain::domain::ports::StoragePort>;
        let security = Arc::new(Yolo) as Arc<dyn SecurityPort>;
        let child_tools = Arc::new(ChildTools {
            executed: parking_lot::Mutex::new(Vec::new()),
        });
        let tools = child_tools.clone() as Arc<dyn ToolSetPort>;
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
        let rows = Arc::new(Rows::default());
        let runner = Arc::new(
            InProcessSubagentRunner::new(
                router.clone() as Arc<dyn StreamingProvider>,
                storage,
                security,
                tools,
                approval,
                scheduler,
                event_bus.clone(),
                node_tree.clone(),
                sandbox,
                spool.clone(),
                authority.clone(),
                root.clone(),
            )
            .with_ledger(rows.clone()),
        );

        let defs = vec![
            agent("search", "Finds things", true, None),
            // A display label equal to the role name must not create a mapping.
            agent("worker", "search", true, None),
            agent("pinned", "Pinned worker", true, Some("fg-pin")),
        ];
        let provider = Arc::new(
            SubagentProvider::new(
                runner.clone() as Arc<dyn SubagentRunner>,
                node_tree,
                Arc::new(tokio::sync::RwLock::new(AgentRegistry::from_agents(
                    defs.clone(),
                ))),
                info,
                spool,
            )
            .with_failover(config, spend_capped),
        );
        provider
            .set_authority(authority.clone(), root.clone())
            .await;
        provider.set_ledger(rows.clone()).await;

        // The composite adapter is the foreground's toolset, exactly as startup
        // composes it: `task` is a registered subagent capability.
        let cta = Arc::new(CompositeToolsetAdapter::new(
            Arc::new(NoTools) as Arc<dyn ToolSetPort>,
            Vec::new(),
            Vec::new(),
            true,
            None,
            None,
            Some(provider.clone()),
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

        Self {
            fg,
            cheap,
            cheap2,
            cta,
            provider,
            runner,
            child_tools,
            rows,
            events: parking_lot::Mutex::new(events),
            event_bus,
            router,
            authority,
            authority_ledger,
            root,
            defs,
            _registration: registration,
            _tmp: tmp,
        }
    }

    fn def(&self, name: &str) -> AgentDef {
        self.defs
            .iter()
            .find(|def| def.name == name)
            .cloned()
            .expect("a registered definition")
    }

    /// SystemNotice `(conversation, text)` pairs emitted on the runner's bus so far.
    fn notice_events(&self) -> Vec<(Option<String>, String)> {
        let mut notices = Vec::new();
        let mut events = self.events.lock();
        while let Ok(event) = events.try_recv() {
            if let AppEvent::SystemNotice {
                conversation_id,
                message,
                ..
            } = event
            {
                notices.push((conversation_id, message));
            }
        }
        notices
    }

    /// SystemNotice texts emitted on the runner's bus so far.
    fn notices(&self) -> Vec<String> {
        self.notice_events()
            .into_iter()
            .map(|(_, message)| message)
            .collect()
    }

    /// One real foreground turn on the router (active provider `fg`, model
    /// `fg-frontier`), carrying `parent_ctx_tokens` into the delegation rail.
    async fn foreground(&self, case: &str, parent_ctx_tokens: u32) {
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
            content: format!("FGMARK-{case} please delegate"),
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
                parent_ctx_tokens,
                None,
                format!("sess-{case}"),
                TurnOrigin::Interactive,
                false,
                None,
                None,
            ),
        )
        .await
        .expect("the foreground turn must finish, not stall");
    }

    /// The foreground's last request (the one that carries the task results).
    fn foreground_followup(&self) -> Captured {
        self.fg
            .chat()
            .into_iter()
            .rev()
            .find(|c| c.is_foreground() && c.has_tool_result())
            .expect("the foreground continued after its tool calls")
    }

    /// No request of any listener carries a key it does not own, and each
    /// listener only ever saw its own bearer.
    fn assert_credentials_stay_home(&self) {
        let own = [
            (&self.fg, KEY_FG),
            (&self.cheap, KEY_CHEAP),
            (&self.cheap2, KEY_CHEAP2),
        ];
        for (listener, key) in own {
            for captured in listener.chat() {
                assert_eq!(
                    captured.authorization.as_deref(),
                    Some(format!("Bearer {key}").as_str()),
                    "a listener sees its own credential and nothing else"
                );
                for (_, other) in own {
                    assert!(
                        !captured.raw.contains(other),
                        "no request body carries a credential"
                    );
                }
            }
            assert_eq!(listener.strays(), 0, "no probe or discovery traffic");
        }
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

fn tools_of(requests: &[Captured]) -> Vec<Vec<String>> {
    requests.iter().map(Captured::tool_names).collect()
}

// ───────────────────────── AC4: roles on dispatch ─────────────────────────

/// One foreground turn delegates four children at once: a role-mapped search
/// worker, an unmapped worker whose DESCRIPTION is `search`, an unknown
/// definition whose NAME has a role entry, and an explicitly pinned definition
/// that also has a role entry. Only the first goes to the cheap provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_role_mapped_search_worker_runs_on_the_cheap_provider_and_no_other_child_does() {
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(
                vec![
                    task_call(
                        "t-search",
                        Some("search"),
                        "find things",
                        "CHILDMARK-SEARCH look",
                    ),
                    // Display labels: the call description and the definition's own
                    // description both say "search".
                    task_call(
                        "t-worker",
                        Some("worker"),
                        "search",
                        "CHILDMARK-WORKER work",
                    ),
                    task_call("t-ghost", Some("ghost"), "search", "CHILDMARK-GHOST ghost"),
                    task_call("t-pinned", Some("pinned"), "search", "CHILDMARK-PINNED pin"),
                ],
                &["WORKER", "GHOST", "PINNED"],
            ),
            cheap: child_script(&["SEARCH"]),
            cheap2: unreachable_script(),
        },
    )
    .await;

    world.foreground("roles", 0).await;

    // The foreground kept its own provider and model for both of its requests.
    let foreground: Vec<Captured> = world
        .fg
        .chat()
        .into_iter()
        .filter(Captured::is_foreground)
        .collect();
    assert_eq!(
        foreground.len(),
        2,
        "one delegation request, one continuation"
    );
    assert!(foreground.iter().all(|c| c.model() == FG_MODEL));
    assert!(foreground[0].tool_names().contains(&"task".to_owned()));
    assert_eq!(
        world.cheap.with_marker("FGMARK").len(),
        0,
        "the foreground never reaches a child's provider"
    );

    // The search child, and only it, reached the cheap listener, on the mapped model.
    let cheap = world.cheap.chat();
    assert_eq!(
        cheap.len(),
        2,
        "one request, one continuation after the Read result"
    );
    for captured in &cheap {
        assert!(captured.mentions("CHILDMARK-SEARCH"));
        assert_eq!(captured.model(), CHEAP_MODEL);
        assert!(!captured.is_foreground());
    }
    assert_eq!(
        world.cheap2.count(),
        0,
        "no alternative was configured or tried"
    );
    assert_eq!(
        world.fg.with_marker("CHILDMARK-SEARCH").len(),
        0,
        "the mapped child did not leave a request on the foreground's provider"
    );

    // Unmapped worker, unknown definition and explicit pin stayed on the
    // foreground provider, each on the model its own rule selects.
    for (marker, model) in [
        ("CHILDMARK-WORKER", FG_DEFAULT_CHILD_MODEL),
        ("CHILDMARK-GHOST", FG_DEFAULT_CHILD_MODEL),
        ("CHILDMARK-PINNED", "fg-pin"),
    ] {
        let seen = world.fg.with_marker(marker);
        assert_eq!(seen.len(), 2, "{marker}: request and continuation");
        assert!(
            seen.iter().all(|c| c.model() == model),
            "{marker}: wrong model {:?}",
            seen.iter().map(Captured::model).collect::<Vec<_>>()
        );
        assert_eq!(
            world.cheap.with_marker(marker).len(),
            0,
            "{marker}: neither a display label, an unknown name nor an explicit model creates a mapping"
        );
    }

    // tool_use / tool_result pairing survives on every route.
    for captured in world
        .fg
        .chat()
        .iter()
        .chain(cheap.iter())
        .filter(|c| c.has_tool_result())
    {
        assert!(
            captured.paired(),
            "an unpaired tool call/result: {}",
            captured.raw
        );
    }
    // The foreground got every child's answer back as a task result.
    let followup = world.foreground_followup();
    for tag in ["SEARCH", "WORKER", "GHOST", "PINNED"] {
        assert!(
            followup.mentions(&format!("ANSWER-{tag}")),
            "ANSWER-{tag} must reach the foreground"
        );
    }

    // A denied tool is absent on EVERY route; the control shows it is visible
    // when nothing denies it (so the capture could have shown it).
    let mut denied_checked = 0;
    for captured in world.fg.chat().iter().chain(cheap.iter()) {
        if captured.is_foreground() {
            continue;
        }
        if captured.mentions("CHILDMARK-GHOST") {
            assert!(
                captured.tool_names().contains(&"Bash".to_owned()),
                "control: the unrestricted default worker is offered Bash: {:?}",
                tools_of(std::slice::from_ref(captured))
            );
        } else {
            denied_checked += 1;
            let names = captured.tool_names();
            assert!(
                !names.contains(&"Bash".to_owned()),
                "Bash leaked: {names:?}"
            );
            assert!(
                names.contains(&"Read".to_owned()),
                "Read is still offered: {names:?}"
            );
        }
    }
    assert_eq!(
        denied_checked, 6,
        "search 2 on cheap, worker 2 and pinned 2 on fg"
    );

    // Receipts: the routed child wrote real per-attempt rows under its actual
    // provider/model and NO estimated `subagent` row; the unrouted children keep
    // the legacy estimate (the control that the estimate path is armed).
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Observed)),
        2,
        "one observed row per admitted attempt: {:?}",
        world.rows.shape()
    );
    assert_eq!(world.rows.for_provider("cheap"), 2);
    assert_eq!(
        world.rows.count("subagent", CHEAP_MODEL, None),
        0,
        "a routed child has no estimated row"
    );
    assert_eq!(
        world.rows.for_provider("subagent"),
        3,
        "the three unrouted children keep the legacy estimated row: {:?}",
        world.rows.shape()
    );
    assert_eq!(
        *world.child_tools.executed.lock(),
        vec!["Read".to_owned(); 4],
        "each child ran its Read once and nobody ran the denied Bash"
    );
    assert_eq!(world.rows.total(), 5);

    world.assert_credentials_stay_home();
}

/// Two roles in flight together: the cheap listener and the foreground's own
/// listener each hold their child's first reply until BOTH requests have
/// arrived, so the test only passes if the children truly overlapped and each
/// landed on its own route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_roles_in_flight_together_each_reach_their_own_provider() {
    let barrier = Arc::new(Barrier::new(2));
    let fg_barrier = barrier.clone();
    let cheap_barrier = barrier.clone();
    let fg: Handler = {
        let delegation = foreground_script(
            vec![
                task_call("t-search", Some("search"), "find", "CHILDMARK-SEARCH one"),
                task_call("t-worker", Some("worker"), "work", "CHILDMARK-WORKER two"),
            ],
            &["WORKER"],
        );
        Arc::new(move |request: &Captured| {
            let reply = delegation(request);
            if request.mentions("CHILDMARK-WORKER") && !request.has_tool_result() {
                reply.rendezvous(&fg_barrier)
            } else {
                reply
            }
        })
    };
    let cheap: Handler = {
        let inner = child_script(&["SEARCH"]);
        Arc::new(move |request: &Captured| {
            let reply = inner(request);
            if !request.has_tool_result() {
                reply.rendezvous(&cheap_barrier)
            } else {
                reply
            }
        })
    };
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg,
            cheap,
            cheap2: unreachable_script(),
        },
    )
    .await;

    world.foreground("interleave", 0).await;

    assert_eq!(world.cheap.count(), 2);
    assert!(
        world
            .cheap
            .chat()
            .iter()
            .all(|c| c.mentions("CHILDMARK-SEARCH") && c.model() == CHEAP_MODEL)
    );
    let worker = world.fg.with_marker("CHILDMARK-WORKER");
    assert_eq!(worker.len(), 2);
    assert!(worker.iter().all(|c| c.model() == FG_DEFAULT_CHILD_MODEL));
    assert_eq!(world.fg.with_marker("CHILDMARK-SEARCH").len(), 0);
    assert_eq!(world.cheap.with_marker("CHILDMARK-WORKER").len(), 0);
    let followup = world.foreground_followup();
    assert!(followup.mentions("ANSWER-SEARCH") && followup.mentions("ANSWER-WORKER"));
    world.assert_credentials_stay_home();
}

// ───────────────────────── AC5: the destination's window ─────────────────────────

fn search_and_worker(search_prompt: &str, worker_prompt: &str) -> Vec<(String, String, String)> {
    vec![
        task_call("t-search", Some("search"), "find", search_prompt),
        task_call("t-worker", Some("worker"), "work", worker_prompt),
    ]
}

/// The child budget guard reads the window of the route's actual target. The
/// foreground model's window (a million tokens) is irrelevant. One token apart
/// the search child is admitted or refused with zero requests; the same parent
/// context is admitted for the worker whose actual window is larger.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_routed_childs_budget_uses_its_own_smaller_window_one_token_apart() {
    // 30 000-token window: the guard admits a parent context of exactly 10 000.
    let at_boundary = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(
                search_and_worker("CHILDMARK-SEARCH a", "CHILDMARK-WORKER a"),
                &["WORKER"],
            ),
            cheap: child_script(&["SEARCH"]),
            cheap2: unreachable_script(),
        },
    )
    .await;
    at_boundary.foreground("edge-fit", 10_000).await;
    assert_eq!(
        at_boundary.cheap.count(),
        2,
        "10 000 tokens fit the 30 000-token window"
    );
    assert_eq!(at_boundary.fg.with_marker("CHILDMARK-WORKER").len(), 2);

    // One token more and it no longer fits the cheap window; nothing is sent
    // there, and the child is NOT silently re-homed to the larger provider.
    let over = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(
                search_and_worker("CHILDMARK-SEARCH b", "CHILDMARK-WORKER b"),
                &["WORKER"],
            ),
            cheap: child_script(&["SEARCH"]),
            cheap2: unreachable_script(),
        },
    )
    .await;
    over.foreground("edge-over", 10_001).await;
    assert_eq!(
        over.cheap.count(),
        0,
        "the refused child sends nothing to the cheap listener"
    );
    assert_eq!(
        over.fg.with_marker("CHILDMARK-SEARCH").len(),
        0,
        "and nothing to the foreground's listener either"
    );
    let followup = over.foreground_followup();
    assert!(
        followup.mentions("exceeds 50% of remaining budget (19999 tokens)"),
        "the verdict is computed from the 30 000-token window: {}",
        followup.raw
    );
    assert_eq!(
        over.fg.with_marker("CHILDMARK-WORKER").len(),
        2,
        "the same parent context is fine at the worker's larger actual window"
    );
    assert!(followup.mentions("ANSWER-WORKER"));
    assert!(!followup.mentions("ANSWER-SEARCH"));
    assert_eq!(
        over.rows.for_provider("cheap"),
        0,
        "no admitted attempt, no receipt"
    );
    over.assert_credentials_stay_home();
}

/// A prompt that cannot fit the cheap window is refused before any request
/// (no truncation, no re-homing); the identical prompt reaches the unrouted
/// worker whose actual window holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_cannot_fit_the_destination_window_is_refused_with_zero_requests() {
    let filler = "x".repeat(140_000); // ~35 000 estimated tokens: over 30 000, under 100 000
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(
                search_and_worker(
                    &format!("CHILDMARK-SEARCH {filler}"),
                    &format!("CHILDMARK-WORKER {filler}"),
                ),
                &["WORKER"],
            ),
            cheap: child_script(&["SEARCH"]),
            cheap2: unreachable_script(),
        },
    )
    .await;

    world.foreground("oversize", 0).await;

    assert_eq!(
        world.cheap.count(),
        0,
        "the oversized request never reaches the small window"
    );
    assert_eq!(world.fg.with_marker("CHILDMARK-SEARCH").len(), 0);
    let followup = world.foreground_followup();
    assert!(
        followup.mentions("does not fit its context window"),
        "the refusal is named, body-free: {}",
        followup.raw
    );
    assert!(!followup.mentions("ANSWER-SEARCH"));
    let worker = world.fg.with_marker("CHILDMARK-WORKER");
    assert_eq!(
        worker.len(),
        2,
        "control: the same prompt fits the worker's actual window"
    );
    assert!(worker.iter().all(|c| c.model() == FG_DEFAULT_CHILD_MODEL));
    assert_eq!(
        world.rows.for_provider("cheap"),
        0,
        "a refused request has no receipt"
    );
}

// ───────────────────────── AC2/AC6/AC7: child failover ─────────────────────────

struct FailoverRun {
    world: World,
}

/// `search` is routed cheap → cheap2 (unless `spend_capped`); `cheap` answers
/// every request with `cheap_reply`.
async fn failover_run(spend_capped: bool, cheap_reply: fn() -> Reply) -> FailoverRun {
    let cheap: Handler = Arc::new(move |request: &Captured| {
        if request.mentions("CHILDMARK-SEARCH") {
            cheap_reply()
        } else {
            unscripted()
        }
    });
    let world = World::new(
        routes(
            &[("search", "cheap", CHEAP_MODEL)],
            search_to_cheap2_route(),
        ),
        spend_capped,
        Scripts {
            fg: foreground_script(
                vec![task_call(
                    "t-search",
                    Some("search"),
                    "find",
                    "CHILDMARK-SEARCH look",
                )],
                &[],
            ),
            cheap,
            cheap2: child_script(&["SEARCH"]),
        },
    )
    .await;
    world.foreground("failover", 0).await;
    FailoverRun { world }
}

fn service_unavailable() -> Reply {
    Reply::status(
        503,
        json!({"error": {"type": "server_error", "message": UPSTREAM_SENTINEL}}),
    )
}

fn authentication_rejected() -> Reply {
    Reply::status(
        401,
        json!({"error": {"type": "invalid_request_error", "code": "invalid_api_key",
                         "message": UPSTREAM_SENTINEL}}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_child_fails_over_once_and_every_admitted_attempt_has_a_real_receipt() {
    let FailoverRun { world } = failover_run(false, service_unavailable).await;

    // A was tried once (no hidden resend), then B served the child: the Read
    // round trip made two requests, both on B, none back on A.
    assert_eq!(world.cheap.count(), 1, "one admission for A");
    let served = world.cheap2.chat();
    assert_eq!(
        served.len(),
        2,
        "B answered, and kept the child for its continuation"
    );
    assert!(served.iter().all(|c| c.model() == CHEAP2_MODEL));
    assert!(served.iter().all(|c| c.mentions("CHILDMARK-SEARCH")));
    assert!(
        served.last().unwrap().paired(),
        "tool_use/tool_result pairing on B"
    );
    // The replacement request offers the same restricted tool list: the denied
    // Bash is absent on B too, and the allowed Read is still there.
    for replacement in &served {
        let names = replacement.tool_names();
        assert!(!names.contains(&"Bash".to_owned()), "Bash on B: {names:?}");
        assert!(names.contains(&"Read".to_owned()), "{names:?}");
    }
    for original in world.cheap.chat() {
        assert!(!original.tool_names().contains(&"Bash".to_owned()));
    }
    assert_eq!(
        world.fg.with_marker("CHILDMARK-SEARCH").len(),
        0,
        "never re-homed to the foreground's provider"
    );

    // One real row per admitted attempt under its actual provider/model: the
    // failed open is unknown, B's two attempts are observed; nothing estimated.
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Unknown)),
        1,
        "{:?}",
        world.rows.shape()
    );
    assert_eq!(
        world
            .rows
            .count("cheap2", CHEAP2_MODEL, Some(UsageProvenance::Observed)),
        2,
        "{:?}",
        world.rows.shape()
    );
    assert_eq!(
        world.rows.for_provider("subagent"),
        0,
        "no estimated child row on top of the receipts"
    );
    assert_eq!(world.rows.total(), 3);

    // One body-free switch notice naming the child's route, addressed to the
    // conversation that owns the child.
    let switch_events: Vec<(Option<String>, String)> = world
        .notice_events()
        .into_iter()
        .filter(|(_, notice)| notice.starts_with(SWITCH_NOTICE_PREFIX))
        .collect();
    let switches: Vec<String> = switch_events
        .iter()
        .map(|(_, notice)| notice.clone())
        .collect();
    assert_eq!(switches.len(), 1, "{switches:?}");
    assert!(
        switches[0].contains("cheap/cheap-m1 -> cheap2/cheap2-m1"),
        "{}",
        switches[0]
    );
    assert!(!switches[0].contains(UPSTREAM_SENTINEL));
    assert_eq!(
        switch_events[0].0.as_deref(),
        Some("conv-failover"),
        "the notice is addressed to the owning conversation"
    );
    assert!(switches[0].contains("subagent 'search'"), "{}", switches[0]);

    // The upstream body and every key stayed out of what the foreground sees.
    let followup = world.foreground_followup();
    assert!(
        followup.mentions("ANSWER-SEARCH"),
        "the foreground's follow-up lacks the child's answer: {}\nrows: {:?}",
        followup.raw,
        world.rows.shape()
    );
    assert!(!followup.mentions(UPSTREAM_SENTINEL));
    world.assert_credentials_stay_home();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_failure_of_a_routed_child_sends_nothing_to_its_alternative() {
    let FailoverRun { world } = failover_run(false, authentication_rejected).await;

    assert_eq!(world.cheap.count(), 1);
    assert_eq!(
        world.cheap2.count(),
        0,
        "an authentication failure is not eligible"
    );
    assert_eq!(world.fg.with_marker("CHILDMARK-SEARCH").len(), 0);
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Unknown)),
        1,
        "the failed open is still an admitted, unknown attempt"
    );
    assert_eq!(world.rows.total(), 1, "{:?}", world.rows.shape());
    let followup = world.foreground_followup();
    assert!(
        followup.mentions("Provider failover stopped"),
        "{}",
        followup.raw
    );
    assert!(!followup.mentions(UPSTREAM_SENTINEL));
    assert!(!followup.mentions("ANSWER-SEARCH"));
    assert!(
        world
            .notices()
            .iter()
            .all(|notice| !notice.starts_with(SWITCH_NOTICE_PREFIX)),
        "no switch happened"
    );
    world.assert_credentials_stay_home();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_a_daily_limit_a_routed_child_gets_no_alternative_and_fails_closed() {
    // Positive control first: the identical script, without the limit, switches.
    let control = failover_run(false, service_unavailable).await;
    assert_eq!(control.world.cheap2.count(), 2, "control: B is reachable");

    let FailoverRun { world } = failover_run(true, service_unavailable).await;

    assert_eq!(world.cheap.count(), 1, "A is still its own primary");
    assert_eq!(
        world.cheap2.count(),
        0,
        "a capped child has no alternative to admit"
    );
    assert_eq!(world.fg.with_marker("CHILDMARK-SEARCH").len(), 0);
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Unknown)),
        1
    );
    assert_eq!(world.rows.total(), 1, "{:?}", world.rows.shape());
    let followup = world.foreground_followup();
    assert!(
        followup.mentions("Provider failover stopped"),
        "{}",
        followup.raw
    );
    assert!(!followup.mentions(UPSTREAM_SENTINEL));
    world.assert_credentials_stay_home();
}

// ───────────────────────── M11: ChangeModel on a routed child ─────────────────────────

/// Runs one child through `SubagentProvider::route_spec` + the real runner so
/// the test holds its `TaskHandle`. The listener serving it holds the first
/// reply open after one chunk; while the child is mid-stream the test sends
/// `ChangeModel`, proves the child consumed it (a later `ReportFull` status
/// can only follow it in the op queue), then lets the child finish.
/// Returns the wire models of the child's requests in order.
async fn change_model_models(definition: &str) -> (Vec<String>, bool, World) {
    let hold = Hold::new();
    let held = hold.clone();
    let serve: Handler = Arc::new(move |request: &Captured| {
        if !request.mentions("CHILDMARK-CHANGE") {
            return unscripted();
        }
        if request.has_tool_result() {
            Reply::text("ANSWER-CHANGE")
        } else {
            Reply::held(
                &[
                    json!({"choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]}),
                ],
                &[
                    tool_event(&[("call-read-CHANGE", "Read", r#"{"file_path":"a.txt"}"#)]),
                    usage_event(),
                ],
                &held,
            )
        }
    });
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: serve.clone(),
            cheap: serve,
            cheap2: unreachable_script(),
        },
    )
    .await;

    let def = world.def(definition);
    let mut spec = LaunchSpecBuilder::from_task_tool(
        "CHILDMARK-CHANGE go",
        &def,
        FG_DEFAULT_CHILD_MODEL,
        ModelTier::CheapAgentic,
        0,
        None,
        &DelegationRestrictions::default(),
    );
    world
        .provider
        .route_spec(&def, &mut spec, "conv-change")
        .expect("the route resolves against the unchanged provider entries");
    let routed = spec.model_route.is_some();
    let mut handle = world
        .runner
        .launch(spec, CancellationToken::new(), None, AgentId::new())
        .await
        .expect("the child launches");

    // The child is mid-stream on its first reply.
    hold.reached().await;
    while handle.status_rx.try_recv().is_ok() {}
    handle
        .command_tx
        .send(Op::ChangeModel("changed-model".to_owned()))
        .await
        .expect("send ChangeModel");
    handle
        .command_tx
        .send(Op::ReportFull)
        .await
        .expect("send ReportFull");
    tokio::time::timeout(LIMIT, handle.status_rx.recv())
        .await
        .expect("ReportFull must be answered, which means ChangeModel was consumed first")
        .expect("status channel");
    hold.release();

    let terminal = tokio::time::timeout(LIMIT, async {
        loop {
            match handle.status_rx.recv().await {
                Some(state @ (NodeState::Completed | NodeState::Failed | NodeState::Cancelled)) => {
                    return state;
                }
                Some(_) => continue,
                None => panic!("status channel closed before a terminal state"),
            }
        }
    })
    .await
    .expect("the child must finish");
    assert_eq!(terminal, NodeState::Completed);

    let models = world
        .fg
        .chat()
        .iter()
        .chain(world.cheap.chat().iter())
        .filter(|c| c.mentions("CHILDMARK-CHANGE"))
        .map(Captured::model)
        .collect();
    (models, routed, world)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_model_is_ignored_by_a_routed_child_and_honoured_by_an_unrouted_one() {
    // Control: an unrouted child follows ChangeModel on its next request.
    let (control, routed, world) = change_model_models("worker").await;
    assert!(!routed, "the control child is not routed");
    assert_eq!(
        control,
        vec![
            FG_DEFAULT_CHILD_MODEL.to_owned(),
            "changed-model".to_owned()
        ],
        "control: ChangeModel takes effect on an unrouted child"
    );
    assert_eq!(world.cheap.count(), 0);

    // A routed child keeps its route's target for every request.
    let (models, routed, world) = change_model_models("search").await;
    assert!(routed, "the search child is routed");
    assert_eq!(
        models,
        vec![CHEAP_MODEL.to_owned(), CHEAP_MODEL.to_owned()],
        "the mid-run change is rejected: the route's window and chain stay resolved together"
    );
    assert_eq!(world.cheap.count(), 2);
    assert_eq!(
        world.fg.count(),
        0,
        "and the child never moved to another provider"
    );
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Observed)),
        2
    );
    assert_eq!(
        world.rows.count("cheap", "changed-model", None) + world.rows.for_provider("fg"),
        0
    );
    world.assert_credentials_stay_home();
}

// ───────────────────────── real fork/join and nested launches ─────────────────────────

fn spoke(label: &str, model: &str, prompt: &str) -> SpokeSpec {
    SpokeSpec {
        id: AgentId::new(),
        label: label.to_owned(),
        prompt: prompt.to_owned(),
        effective_model: model.to_owned(),
        tier: ModelTier::Flagship,
        tools_allow: ToolPolicy::Denylist {
            tools: BTreeSet::from(["Bash".to_owned()]),
        },
        waits_for: Vec::new(),
        role: SpokeRole::Leaf,
        agent_definition: None,
    }
}

/// Drives `spokes` through the real `ForkJoinExecutor` → real runner and returns
/// the specs the executor built.
async fn run_wave(world: &World, spokes: Vec<SpokeSpec>) -> Vec<AgentLaunchSpec> {
    let specs = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tap = Arc::new(SpecTap {
        inner: world.runner.clone() as Arc<dyn SubagentRunner>,
        specs: specs.clone(),
    }) as Arc<dyn SubagentRunner>;
    let executor = ForkJoinExecutor::new(
        tap,
        world.authority.clone(),
        world.authority_ledger.clone(),
        world.event_bus.clone(),
        Arc::new(SystemClock::default()) as Arc<dyn Clock>,
        world.root.clone(),
    );
    let (bus, rx) = EventBus::new(16);
    std::mem::forget(rx);
    let executor = executor
        .with_spoke_router(world.provider.clone())
        .with_supervisor(Arc::new(
            rustain::infrastructure::supervisor::Supervisor::new(
                FORK_JOIN_SPAWN_CAP,
                FORK_JOIN_SPAWN_CAP,
                world.authority_ledger.clone(),
                world.root.clone(),
                Arc::new(MockClock::at_wall_ms(0)),
                Arc::new(bus),
            )
            .with_nodes(Arc::new(NodeTree::new())),
        ));
    let concurrency = spokes.len().clamp(1, FORK_JOIN_SPAWN_CAP);
    let outcome = tokio::time::timeout(
        LIMIT,
        executor.run_wave(
            ForkJoinRequest {
                coordinator: AgentId::root(),
                spokes,
                wait_policy: WaitPolicy::All,
                concurrency,
                session_id: None,
                groups: Vec::new(),
            },
            CancellationToken::new(),
            None,
        ),
    )
    .await
    .expect("the wave must finish, not stall")
    .map(|_| ())
    .map_err(|error| error.to_string());
    assert_eq!(outcome, Ok(()), "the wave ran");
    #[allow(clippy::let_and_return)]
    let launched = specs.lock().clone();
    launched
}

/// Spokes have no definition identity, so no role entry can capture them: a
/// spoke LABELLED `search` keeps the explicit model it was launched with, on the
/// foreground's provider, with its tool denial intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_join_spokes_keep_their_explicit_model_and_no_role_captures_a_label() {
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(vec![], &["SPOKEA", "SPOKEB"]),
            cheap: child_script(&["SPOKEA", "SPOKEB"]),
            cheap2: unreachable_script(),
        },
    )
    .await;

    let launched = run_wave(
        &world,
        vec![
            spoke("search", "fg-spoke-a", "CHILDMARK-SPOKEA first"),
            spoke("worker", "fg-spoke-b", "CHILDMARK-SPOKEB second"),
        ],
    )
    .await;

    assert_eq!(launched.len(), 2);
    assert!(
        launched.iter().all(|spec| spec.model_route.is_none()),
        "{launched:?}"
    );
    for (marker, model) in [
        ("CHILDMARK-SPOKEA", "fg-spoke-a"),
        ("CHILDMARK-SPOKEB", "fg-spoke-b"),
    ] {
        let seen = world.fg.with_marker(marker);
        assert!(
            !seen.is_empty(),
            "{marker} reached the foreground's provider"
        );
        assert!(
            seen.iter().all(|c| c.model() == model),
            "{marker}: {:?}",
            seen.iter().map(Captured::model).collect::<Vec<_>>()
        );
        assert!(
            seen.iter()
                .all(|c| !c.tool_names().contains(&"Bash".to_owned()))
        );
        assert_eq!(
            world.cheap.with_marker(marker).len(),
            0,
            "{marker}: no label maps a role"
        );
    }
    assert_eq!(world.cheap.count(), 0);
    assert_eq!(world.cheap2.count(), 0);
    world.assert_credentials_stay_home();
}

/// A nested coordinator delegates to a grandchild: the coordinator itself makes
/// no provider request, and the grandchild keeps its explicit model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_coordinators_grandchild_keeps_its_explicit_model() {
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(vec![], &["NESTED", "COORD"]),
            cheap: child_script(&["NESTED", "COORD"]),
            cheap2: unreachable_script(),
        },
    )
    .await;
    let mut coordinator = spoke("search", "fg-coordinator", "CHILDMARK-COORD plan");
    coordinator.role = SpokeRole::Coordinator {
        grandchildren: vec![spoke("search", "fg-nested-pin", "CHILDMARK-NESTED leaf")]
            .into_boxed_slice(),
        concurrency: 1,
        wait_policy: WaitPolicy::All,
    };

    let launched = run_wave(&world, vec![coordinator]).await;

    assert!(launched.iter().all(|spec| spec.model_route.is_none()));
    assert_eq!(
        world.fg.with_marker("CHILDMARK-COORD").len(),
        0,
        "a coordinator is a pure delegation node: it asks no provider anything"
    );
    let nested = world.fg.with_marker("CHILDMARK-NESTED");
    assert!(
        !nested.is_empty(),
        "the grandchild reached the foreground's provider"
    );
    assert!(nested.iter().all(|c| c.model() == "fg-nested-pin"));
    assert!(
        nested
            .iter()
            .all(|c| !c.tool_names().contains(&"Bash".to_owned()))
    );
    assert_eq!(
        world.cheap.count(),
        0,
        "a label equal to a role name maps nothing"
    );
    world.assert_credentials_stay_home();
}

// ───────────────────── destination window: larger, smaller, unknown ─────────────────────

/// Context windows of the two non-foreground destinations. `cheap2: None` makes
/// the destination's window genuinely unknown (see [`Opaque`]).
struct Windows {
    cheap: u32,
    cheap2: Option<u32>,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            cheap: CHEAP_WINDOW,
            cheap2: Some(CHEAP_WINDOW),
        }
    }
}

/// The real adapter, but its catalogue and default window are empty: the
/// destination's window cannot be established. Requests still travel over the
/// adapter's own HTTP path.
struct Opaque(Arc<dyn StreamingProvider>);

#[async_trait]
impl StreamingProvider for Opaque {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<
        BoxStream<'static, rustain::domain::models::StreamChunk>,
        rustain::domain::errors::ProviderError,
    > {
        self.0.stream_completion(messages, options).await
    }
    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        self.0.abort().await
    }
    fn provider_id(&self) -> String {
        self.0.provider_id()
    }
    fn list_models(&self) -> Vec<ModelDescriptor> {
        Vec::new()
    }
    fn default_context_window(&self, _model: &str) -> Option<u32> {
        None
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

/// `search` on the 30 000-token cheap provider, `worker` on `cheap2`.
fn window_roles() -> FailoverConfig {
    routes(
        &[
            ("search", "cheap", CHEAP_MODEL),
            ("worker", "cheap2", CHEAP2_MODEL),
        ],
        Vec::new(),
    )
}

fn window_scripts() -> Scripts {
    Scripts {
        fg: foreground_script(
            search_and_worker("CHILDMARK-SEARCH w", "CHILDMARK-WORKER w"),
            &[],
        ),
        cheap: child_script(&["SEARCH"]),
        cheap2: child_script(&["WORKER"]),
    }
}

/// The same parent context is refused by the small destination window and
/// admitted by a LARGER one, although the foreground's default child window
/// (100 000) would have refused it too: the window is the destination's, in both
/// directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_child_budget_follows_the_destination_window_smaller_and_larger() {
    let world = World::with_windows(
        window_roles(),
        false,
        window_scripts(),
        Windows {
            cheap: CHEAP_WINDOW,
            cheap2: Some(300_000),
        },
    )
    .await;

    // 60 000 tokens: over half of what remains of 30 000 and of 100 000, under
    // half of what remains of 300 000.
    world.foreground("larger", 60_000).await;

    assert_eq!(
        world.cheap.count(),
        0,
        "30 000 tokens cannot hold the parent"
    );
    let worker = world.cheap2.with_marker("CHILDMARK-WORKER");
    assert_eq!(worker.len(), 2, "the 300 000-token destination admits it");
    assert!(worker.iter().all(|c| c.model() == CHEAP2_MODEL));
    assert_eq!(
        world.fg.with_marker("CHILDMARK-WORKER").len()
            + world.fg.with_marker("CHILDMARK-SEARCH").len(),
        0,
        "neither child fell back to the foreground's provider"
    );
    let followup = world.foreground_followup();
    assert!(followup.mentions("ANSWER-WORKER"));
    assert!(!followup.mentions("ANSWER-SEARCH"));
    assert!(
        followup.mentions("remaining budget (0 tokens)"),
        "the small verdict is computed from the destination's 30 000: {}",
        followup.raw
    );
    world.assert_credentials_stay_home();
}

/// A destination whose window cannot be established receives nothing; the
/// child with a known window is unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_destination_window_is_unknown_is_refused_with_zero_requests() {
    let world = World::with_windows(
        window_roles(),
        false,
        window_scripts(),
        Windows {
            cheap: CHEAP_WINDOW,
            cheap2: None,
        },
    )
    .await;

    world.foreground("unknown-window", 0).await;

    assert_eq!(
        world.cheap2.count(),
        0,
        "an unknown window is not a licence to send"
    );
    assert_eq!(world.fg.with_marker("CHILDMARK-WORKER").len(), 0);
    assert_eq!(
        world.rows.for_provider("cheap2"),
        0,
        "a refused request has no receipt"
    );
    let followup = world.foreground_followup();
    assert!(!followup.mentions("ANSWER-WORKER"), "{}", followup.raw);
    assert!(
        followup.mentions("ANSWER-SEARCH"),
        "control: the child whose window is known still runs"
    );
    assert_eq!(world.cheap.count(), 2);
}

// ───────────────────── switch notices reach their own conversation ─────────────────────

/// The child's switch notice is emitted on the runner's bus (the only sink the
/// runner owns) addressed to the conversation that owns the child. Two
/// conversations that fail over on the same route each get exactly their own.
/// The notice names the role, not a child id, so two children of one role in ONE
/// conversation are not distinguishable by text (reported as a gap).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_childs_switch_notice_is_addressed_to_its_owning_conversation_only() {
    let cheap: Handler = Arc::new(|request: &Captured| {
        if request.mentions("CHILDMARK-SEARCH") {
            service_unavailable()
        } else {
            unscripted()
        }
    });
    let world = World::new(
        routes(
            &[("search", "cheap", CHEAP_MODEL)],
            search_to_cheap2_route(),
        ),
        false,
        Scripts {
            fg: foreground_script(
                vec![task_call(
                    "t-search",
                    Some("search"),
                    "find",
                    "CHILDMARK-SEARCH look",
                )],
                &[],
            ),
            cheap,
            cheap2: child_script(&["SEARCH"]),
        },
    )
    .await;

    world.foreground("owner-a", 0).await;
    world.foreground("owner-b", 0).await;

    let switches: Vec<(Option<String>, String)> = world
        .notice_events()
        .into_iter()
        .filter(|(_, notice)| notice.starts_with(SWITCH_NOTICE_PREFIX))
        .collect();
    assert_eq!(switches.len(), 2, "one notice per child: {switches:?}");
    let owners: BTreeSet<Option<String>> =
        switches.iter().map(|(owner, _)| owner.clone()).collect();
    assert_eq!(
        owners,
        BTreeSet::from([
            Some("conv-owner-a".to_owned()),
            Some("conv-owner-b".to_owned())
        ]),
        "each notice is addressed to exactly one owning conversation, never global or shared"
    );
    for (_, notice) in &switches {
        assert!(notice.contains("subagent 'search'"), "{notice}");
        assert!(!notice.contains(UPSTREAM_SENTINEL));
    }
    assert_eq!(world.cheap.count(), 2);
    assert_eq!(world.cheap2.count(), 4);
}

// ───────────────────── spokes with a definition identity (intended behaviour) ─────────────────────
//
// Written against the intended API, ahead of the builder: `SpokeSpec` gains
// `agent_definition: Option<String>` (the resolved definition name), and an
// EMPTY `effective_model` means the spoke is unpinned.

fn with_definition(mut spoke: SpokeSpec, definition: &str) -> SpokeSpec {
    spoke.agent_definition = Some(definition.to_owned());
    spoke
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unpinned_spoke_follows_its_definitions_role_and_a_pinned_spoke_stays_put() {
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(vec![], &["SPOKEW", "SPOKEP"]),
            cheap: child_script(&["SPOKES", "SPOKEP"]),
            cheap2: unreachable_script(),
        },
    )
    .await;

    let launched = run_wave(
        &world,
        vec![
            // unpinned + mapped definition: the cheap provider
            with_definition(spoke("plain", "", "CHILDMARK-SPOKES mapped"), "search"),
            // unpinned + unmapped definition: stays on the foreground's provider
            with_definition(spoke("search", "", "CHILDMARK-SPOKEW unmapped"), "worker"),
            // pinned (explicit model, no chain) wins over a mapped definition
            with_definition(
                spoke("plain", "fg-spoke-a", "CHILDMARK-SPOKEP pinned"),
                "search",
            ),
        ],
    )
    .await;

    let route_of = |marker: &str| {
        launched
            .iter()
            .find(|spec| spec.prompt.contains(marker))
            .unwrap_or_else(|| panic!("{marker} was launched"))
            .model_route
            .clone()
    };
    assert!(
        route_of("CHILDMARK-SPOKES").is_some(),
        "the mapped spoke is routed"
    );
    assert!(route_of("CHILDMARK-SPOKEW").is_none());
    assert!(
        route_of("CHILDMARK-SPOKEP").is_none(),
        "an explicit model with no chain stays pinned"
    );

    let mapped = world.cheap.with_marker("CHILDMARK-SPOKES");
    assert_eq!(
        mapped.len(),
        2,
        "the mapped spoke reached the cheap listener"
    );
    assert!(mapped.iter().all(|c| c.model() == CHEAP_MODEL));
    assert!(
        mapped
            .iter()
            .all(|c| !c.tool_names().contains(&"Bash".to_owned()))
    );
    assert_eq!(world.fg.with_marker("CHILDMARK-SPOKES").len(), 0);

    let unmapped = world.fg.with_marker("CHILDMARK-SPOKEW");
    assert!(
        !unmapped.is_empty(),
        "the unmapped spoke stayed on the foreground's provider"
    );
    assert!(
        unmapped
            .iter()
            .all(|c| !c.model().is_empty() && c.model() != CHEAP_MODEL)
    );
    assert_eq!(world.cheap.with_marker("CHILDMARK-SPOKEW").len(), 0);

    let pinned = world.fg.with_marker("CHILDMARK-SPOKEP");
    assert!(!pinned.is_empty());
    assert!(pinned.iter().all(|c| c.model() == "fg-spoke-a"));
    assert_eq!(world.cheap.with_marker("CHILDMARK-SPOKEP").len(), 0);
    assert_eq!(
        world
            .rows
            .count("cheap", CHEAP_MODEL, Some(UsageProvenance::Observed)),
        2,
        "{:?}",
        world.rows.shape()
    );
    world.assert_credentials_stay_home();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_spoke_whose_exact_pair_has_a_chain_fails_over_with_receipts() {
    let config = routes(
        &[],
        vec![FailoverRouteConfig {
            provider: "fg".to_owned(),
            model: "fg-spoke-pin".to_owned(),
            alternatives: vec![ModelTarget::new("cheap2", CHEAP2_MODEL)],
        }],
    );
    let fg: Handler = Arc::new(|request: &Captured| {
        if request.mentions("CHILDMARK-SPOKEPIN") {
            service_unavailable()
        } else {
            unscripted()
        }
    });
    let world = World::new(
        config,
        false,
        Scripts {
            fg,
            cheap: unreachable_script(),
            cheap2: child_script(&["SPOKEPIN"]),
        },
    )
    .await;

    let launched = run_wave(
        &world,
        vec![with_definition(
            spoke("plain", "fg-spoke-pin", "CHILDMARK-SPOKEPIN go"),
            "worker",
        )],
    )
    .await;

    let route = launched[0]
        .model_route
        .clone()
        .expect("a pinned pair with a chain is routed");
    assert_eq!(route.targets.len(), 2);
    assert_eq!(
        world.fg.with_marker("CHILDMARK-SPOKEPIN").len(),
        1,
        "one admission for A"
    );
    let served = world.cheap2.chat();
    assert_eq!(
        served.len(),
        2,
        "B answered and kept the spoke for its continuation"
    );
    assert!(served.iter().all(|c| c.model() == CHEAP2_MODEL));
    assert!(
        served
            .iter()
            .all(|c| !c.tool_names().contains(&"Bash".to_owned()))
    );
    assert!(served.last().unwrap().paired());
    assert_eq!(world.cheap.count(), 0);
    assert_eq!(
        world
            .rows
            .count("fg", "fg-spoke-pin", Some(UsageProvenance::Unknown)),
        1,
        "{:?}",
        world.rows.shape()
    );
    assert_eq!(
        world
            .rows
            .count("cheap2", CHEAP2_MODEL, Some(UsageProvenance::Observed)),
        2
    );
    assert_eq!(
        world.rows.total(),
        3,
        "no estimated row on top of the receipts"
    );
    world.assert_credentials_stay_home();
}

/// The denial lives on the DEFINITION (`search` denies Bash), not on the spoke:
/// a spoke that inherits everything must still not be offered the denied tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_definitions_tool_denial_applies_to_a_spoke_that_carries_none() {
    let world = World::new(
        role_map(),
        false,
        Scripts {
            fg: foreground_script(vec![], &[]),
            cheap: child_script(&["SPOKEDENY"]),
            cheap2: unreachable_script(),
        },
    )
    .await;
    let mut inheriting = with_definition(spoke("plain", "", "CHILDMARK-SPOKEDENY go"), "search");
    inheriting.tools_allow = ToolPolicy::InheritFromParent;

    let launched = run_wave(&world, vec![inheriting]).await;
    assert_ne!(
        launched[0].tools_allow,
        ToolPolicy::InheritFromParent,
        "the definition's policy narrowed the spoke's"
    );
    let served = world.cheap.with_marker("CHILDMARK-SPOKEDENY");
    assert!(!served.is_empty(), "the spoke reached the cheap listener");
    assert!(
        served
            .iter()
            .all(|c| !c.tool_names().contains(&"Bash".to_owned()))
    );
    world.assert_credentials_stay_home();
}

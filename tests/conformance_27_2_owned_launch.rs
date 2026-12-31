#![cfg(all(feature = "openai", feature = "mcp"))]
//! Story 27.2 slice 1 (unit 1D) — start and account, witnessed through the real
//! runner, spool, ledger and provider stack.
//!
//! Front doors: the real `InProcessSubagentRunner` (`preflight_owned`, `launch`
//! under `scope_launch` with the same `OwnedLaunch` attachment the background
//! path hands it), the real `SubagentProvider` through `CapabilityProvider::invoke`
//! and through `CompositeToolsetAdapter::execute_invocation` / `ToolScheduler`,
//! and the real `ChildSpend`, `LineageSet` and `SubagentSpool`. The provider is
//! the production OpenAI-compatible adapter pointed at a loopback listener
//! (127.0.0.1 only). A child's reply is held at the listener behind a gate, so
//! "the request is on the wire" and "the child is still live" are facts observed
//! at the listener, never a sleep.
//!
//! Not reachable from an integration test, and therefore not witnessed here:
//! `SubagentProvider::with_owned_policy`, `invoke_scoped`, `OwnerTasks`
//! (`adopt`, `authorize`, `shutdown_owner`) and `LaunchContext` minting by the
//! host (`OwnedSessions`, `with_owned_turn`) are all `pub(crate)` or private, and
//! no composition supplies an owned policy in this slice. So these cannot be
//! driven end to end from `tests/`: a background batch registered by the
//! supervisor, its handle adoption, an owner's positive read of its own output,
//! `shutdown_owner` draining one owner while another's child keeps running, and
//! the scheduler delivering a host `Owned` call into `invoke_background`. They are
//! covered by the in-crate tests of `owned_tasks.rs`. What this file witnesses
//! instead is every rule beneath them that has a public production entry:
//! cancellation of an owner's session token against the real runner, the
//! protected spool and its denial at the provider, funding, lineage and refusals.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use rustain::adapters::agent_registry::AgentRegistry;
use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use rustain::adapters::provider::{ProviderRegistry, ProviderRouter};
use rustain::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use rustain::domain::clock::SystemClock;
use rustain::domain::errors::{PermissionError, StorageError, ToolError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::capability_registry::{RegisterHandle, RegisteredCapability};
use rustain::domain::models::conversation_delivery::SessionIncarnation;
use rustain::domain::models::failover::ChildRoute;
use rustain::domain::models::launch_spec::DelegationProfile;
use rustain::domain::models::owned_work::{LineageSet, OwnedRefusal, WorkPermit};
use rustain::domain::models::reasoning::Reasoning;
use rustain::domain::models::tool_call::{ApprovalSource, ToolCall, ToolCallRequest};
use rustain::domain::models::{
    AgentId, AgentLaunchSpec, CapabilityId, CapabilityToken, DelegationRestrictions, FileOperation,
    ModelCapability, ModelDescriptor, ModelTarget, ModelTier, NodeState, PathAccessType,
    PermissionMode, ProviderConfig, ProviderDescriptor, SandboxPolicy, SubagentError, TaskHandle,
    TokenUsage, ToolDefinition, ToolInvocation, ToolPolicy, ToolResult, TrustTier,
    UsageLedgerEntry,
};
use rustain::domain::ports::{
    AuthorityProvider, BackgroundHost, CapabilityProvider, LaunchContext, OwnedCall, OwnerKey,
    ParentRoute, ProviderInfoPort, SecurityPort, StreamingProvider, SubagentRunner, ToolSetPort,
    WorkOrigin, scope_launch,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::provider_factory::build_provider_for_config_with_key;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::subagent::owned_funding::{
    FigureBasis, OwnedFunding, OwnedLaunch, SpendFigure,
};
use rustain::infrastructure::subagent::protected_ids::{ProtectedNamespace, names_a_path};
use rustain::infrastructure::subagent::{ChildBudgetPolicy, ChildSpend, NodeTree, SubagentSpool};

/// Hard cap on every wait; nothing here synchronises on a fixed sleep.
const LIMIT: Duration = Duration::from_secs(30);

const KEY: &str = "KEY-OWNED-272-CANARY";
const FG_MODEL: &str = "fg-frontier";
const CHILD_MODEL: &str = "fg-mini";
const CONVERSATION: &str = "conv-27-2";

/// What a scripted reply reports for its one operation.
const USUAL_USAGE: (u32, u32) = (11, 7);

/// Every provider request reserves its worst case first: the 4096-token output
/// maximum plus the input ceiling. A 6 000 token allowance therefore covers one
/// reservation in flight but never two; once usage settles it covers any number.
const ONE_REQUEST_FLOOR: u64 = 4_096;
const TIGHT_ALLOWANCE: u64 = 6_000;

// ───────────────────────── scripted loopback listener ─────────────────────────

#[derive(Clone, Debug)]
struct Captured {
    path: String,
    raw: String,
}

impl Captured {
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

impl Reply {
    /// A text answer whose last bytes wait behind `gate`.
    fn held_text(text: &str, gate: &Arc<Gate>) -> Self {
        let usage = json!({"choices": [], "usage": {
            "prompt_tokens": USUAL_USAGE.0, "completion_tokens": USUAL_USAGE.1}});
        Self {
            status: 200,
            head: frame(&[
                json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
            ]),
            tail: format!(
                "{}data: [DONE]\n\n",
                frame(&[
                    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
                    usage,
                ])
            ),
            hold: Some(gate.clone()),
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

    /// Provider requests the children (and nothing else) made so far.
    fn requests(&self) -> usize {
        self.state.chat.lock().len()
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
    Some(Captured {
        path,
        raw: String::from_utf8_lossy(&body).into_owned(),
    })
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
    let reply = (state.handler)(&request);
    match &reply.hold {
        None => {
            let body = format!("{}{}", reply.head, reply.tail);
            let content_type = if reply.status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 {} Status\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                reply.status,
                body.len(),
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Some(hold) => {
            let headers = format!(
                "HTTP/1.1 {} OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                reply.status,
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

/// A child answers `ANSWER-<tag>`, held behind `gate`.
fn script(gate: Arc<Gate>) -> Handler {
    Arc::new(
        move |request: &Captured| match request.tag_after("CHILDMARK-") {
            Some(tag) => Reply::held_text(&format!("ANSWER-{tag}"), &gate),
            None => Reply::unscripted(),
        },
    )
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

/// The session usage ledger as the runner sees it: every appended row, in order.
#[derive(Default)]
struct RecordingLedger {
    rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
}

#[async_trait]
impl rustain::domain::ports::UsageLedgerPort for RecordingLedger {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        self.rows.lock().push(entry);
        Ok(())
    }
    async fn read_session(&self, _session_id: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.rows.lock().clone())
    }
    async fn read_since(
        &self,
        _since_unix_ms: i64,
        _mode: rustain::domain::ports::LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.rows.lock().clone())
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

// ───────────────────────── the rig ─────────────────────────

/// A real runner, provider, composite adapter, scheduler, spool and ledger over
/// one loopback listener. `allowance` is the per-child token allowance: `Some`
/// is the funded host owned launches need, `None` is the unmetered host the
/// foreground has always run on.
struct Rig {
    listener: Listener,
    gate: Arc<Gate>,
    runner: Arc<InProcessSubagentRunner>,
    provider: Arc<SubagentProvider>,
    cta: Arc<CompositeToolsetAdapter>,
    scheduler: Arc<ToolScheduler>,
    spool: Arc<SubagentSpool>,
    spool_dir: std::path::PathBuf,
    ledger: Arc<RecordingLedger>,
    _events: mpsc::UnboundedReceiver<AppEvent>,
    _registration: RegisterHandle,
    _tmp: tempfile::TempDir,
}

impl Rig {
    async fn new(allowance: Option<u64>) -> Self {
        let gate = Gate::new();
        let listener = Listener::start(script(gate.clone())).await;

        let adapter =
            build_provider_for_config_with_key("fg", &entry(FG_MODEL, &listener.base_url()), KEY)
                .expect("the adapter builds against its loopback origin");
        adapter.set_discovered_models(vec![
            descriptor(FG_MODEL, 1_000_000),
            descriptor(CHILD_MODEL, 100_000),
            descriptor("fg-spoke", 100_000),
        ]);
        let provider: Arc<dyn StreamingProvider> = adapter;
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
        let spool_dir = tmp.path().join("spool");
        let spool = Arc::new(SubagentSpool::new(spool_dir.clone()).await.expect("spool"));
        let root = CapabilityToken::r1_root(AgentId::root());
        let authority_ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            Arc::new(SystemClock::default()),
        ));
        let authority: Arc<dyn AuthorityProvider> = Arc::new(
            rustain::adapters::authority::InProcessAuthorityProvider::new(authority_ledger),
        );

        let ledger = Arc::new(RecordingLedger::default());
        let mut runner = InProcessSubagentRunner::new(
            router.clone() as Arc<dyn StreamingProvider>,
            storage,
            security.clone(),
            tools,
            approval,
            scheduler,
            event_bus,
            node_tree.clone(),
            sandbox,
            spool.clone(),
            authority.clone(),
            root.clone(),
        )
        .with_ledger(ledger.clone());
        if let Some(tokens) = allowance {
            let policy = ChildBudgetPolicy::new(Some(tokens), None, HashMap::new())
                .expect("a dimension is configured");
            runner = runner.with_child_budget(policy);
        }
        let runner = Arc::new(runner);

        let mut subagent = SubagentProvider::new(
            runner.clone() as Arc<dyn SubagentRunner>,
            node_tree,
            Arc::new(tokio::sync::RwLock::new(AgentRegistry::from_agents(
                Vec::new(),
            ))),
            info,
            spool.clone(),
        );
        if allowance.is_some() {
            subagent = subagent.with_child_accounting();
        }
        let subagent = Arc::new(subagent);
        subagent.set_authority(authority, root).await;

        let cta = Arc::new(CompositeToolsetAdapter::new(
            Arc::new(NoTools) as Arc<dyn ToolSetPort>,
            Vec::new(),
            Vec::new(),
            true,
            None,
            None,
            Some(subagent.clone()),
        ));
        let registration = cta
            .capability_registry()
            .register(RegisteredCapability {
                trust: TrustTier::Verified,
                id: task_capability(),
                protocol: "subagent".into(),
                provider_id: "subagent".into(),
                name: "task".into(),
                description: "Dispatch a subagent".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "description": {"type": "string"},
                        "prompt": {"type": "string"},
                        "subagent_type": {"type": "string"},
                        "task_id": {"type": "string"},
                        "background": {"type": "boolean"}
                    },
                    "required": ["description", "prompt"]
                }),
                parallel_safe: true,
            })
            .await
            .expect("register the task capability");
        let foreground = ToolScheduler::new(
            security,
            cta.clone() as Arc<dyn ToolSetPort>,
            ApprovalRuntime::new(
                16,
                Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
            ),
            16,
        );

        Self {
            listener,
            gate,
            runner,
            provider: subagent,
            cta,
            scheduler: foreground,
            spool,
            spool_dir,
            ledger,
            _events: events,
            _registration: registration,
            _tmp: tmp,
        }
    }

    /// Admit an owned launch on the real runner; refusing registers nothing.
    fn preflight(
        &self,
        call: &OwnedCall,
        spec: &AgentLaunchSpec,
        prior: Option<&OwnedFunding>,
    ) -> Result<OwnedFunding, OwnedRefusal> {
        let runner: &InProcessSubagentRunner = &self.runner;
        runner.preflight_owned(call, spec, prior)
    }

    /// Reserve one unit of `lineage` and launch under it with `funding` and
    /// `namespace`, exactly as the background path hands them to the runner.
    async fn launch_counted(
        &self,
        lineage: &LineageSet,
        funding: &OwnedFunding,
        namespace: &ProtectedNamespace,
        spec: AgentLaunchSpec,
        cancel: CancellationToken,
    ) -> Result<TaskHandle, SubagentError> {
        let permit = lineage
            .reserve(1)
            .expect("a unit of work is left")
            .pop()
            .expect("one permit");
        let ctx = LaunchContext::Counted {
            lineage: lineage.clone(),
            permit,
            attachment: Some(Box::new(OwnedLaunch::new(
                funding.clone(),
                namespace.clone(),
            ))),
        };
        scope_launch(ctx, self.runner.launch(spec, cancel, None, AgentId::new())).await
    }

    /// A launch no host counted: an ordinary foreground child.
    async fn launch_ordinary(&self, tag: &str) -> TaskHandle {
        scope_launch(
            LaunchContext::Ordinary,
            self.runner.launch(
                routed_spec(tag),
                CancellationToken::new(),
                None,
                AgentId::new(),
            ),
        )
        .await
        .expect("an ordinary launch is admitted")
    }

    /// Run one owned child to completion and return it with its namespace.
    async fn finished_owned_child(&self, tag: &str) -> (ProtectedNamespace, TaskHandle) {
        self.gate.open();
        let lineage = LineageSet::seed(1);
        let call = owned_call(1, "conv-owner", operator_origin(&lineage), true);
        let spec = routed_spec(tag);
        let funding = self.preflight(&call, &spec, None).expect("admitted");
        let namespace = ProtectedNamespace::fresh();
        let mut handle = self
            .launch_counted(
                &lineage,
                &funding,
                &namespace,
                spec,
                CancellationToken::new(),
            )
            .await
            .expect("launched");
        assert_eq!(await_terminal(&mut handle).await, NodeState::Completed);
        self.deregistered(&handle.agent_id).await;
        (namespace, handle)
    }

    /// Wait until the registry has dropped a finished child: its status watch
    /// closes on deregistration, which follows the terminal state asynchronously.
    async fn deregistered(&self, agent: &AgentId) {
        let Some(mut status) = self.runner.registry().status_rx(agent).await else {
            return;
        };
        tokio::time::timeout(LIMIT, async { while status.changed().await.is_ok() {} })
            .await
            .expect("a finished child must be deregistered");
    }

    async fn children(&self) -> usize {
        self.runner.registry().snapshot().await.len()
    }

    async fn call(&self, tool: &str, input: Value) -> ToolResult {
        let id = CapabilityId {
            protocol: "subagent".into(),
            server: String::new(),
            tool: tool.into(),
        };
        self.provider
            .invoke(&id, input, CancellationToken::new())
            .await
            .expect("the provider answers every task call with a result")
    }

    /// The foreground `task` entry the composite adapter offers, with the host's
    /// statement about background work for this one call.
    async fn invoke(
        &self,
        input: Value,
        background: Option<&BackgroundHost>,
    ) -> Result<ToolResult, ToolError> {
        let invocation = ToolInvocation {
            conversation_id: CONVERSATION,
            route: None,
            permission_resolution: None,
            agent_restriction: None,
            skill_restriction: None,
            parent_ctx_tokens: 0,
            parent_trace: None,
            parent_effort: Reasoning::ModelDefault,
            background,
            plan_file: None,
        };
        self.cta
            .execute_invocation(
                "task",
                "tu-27-2",
                input,
                CancellationToken::new(),
                None,
                &invocation,
            )
            .await
    }
}

fn task_capability() -> CapabilityId {
    CapabilityId {
        protocol: "subagent".into(),
        server: String::new(),
        tool: "task".into(),
    }
}

fn routed_spec(tag: &str) -> AgentLaunchSpec {
    AgentLaunchSpec {
        prompt: format!("CHILDMARK-{tag} do the work"),
        effective_model: CHILD_MODEL.into(),
        tier: ModelTier::CheapAgentic,
        tools_allow: ToolPolicy::InheritFromParent,
        parent_ctx_tokens: 0,
        sandbox_override: None,
        parent_trace: None,
        isolated: false,
        delegation: DelegationProfile::Child,
        inherited_skill_restriction: None,
        model_route: Some(ChildRoute {
            role: "worker".into(),
            session_id: CONVERSATION.into(),
            targets: vec![ModelTarget::new("fg", CHILD_MODEL)],
        }),
        agent_definition: None,
        effort: None,
    }
}

fn owned_call(tab: u64, conversation: &str, origin: WorkOrigin, acceptance: bool) -> OwnedCall {
    OwnedCall {
        owner: OwnerKey {
            tab,
            conversation: conversation.into(),
            incarnation: SessionIncarnation::from_bytes([tab as u8; 16]),
        },
        grant: CapabilityToken::r1_root(AgentId::root()),
        restrictions: DelegationRestrictions::default(),
        session_cancel: CancellationToken::new(),
        parent_route: ParentRoute {
            provider_id: "anthropic".into(),
            model: "claude".into(),
            acceptance,
        },
        origin,
    }
}

/// An operator turn whose lineage cell the first counted launch already seeded.
fn operator_origin(lineage: &LineageSet) -> WorkOrigin {
    let cell = Arc::new(OnceLock::new());
    cell.set(lineage.clone()).expect("a fresh cell");
    WorkOrigin::Operator(cell)
}

async fn await_terminal(handle: &mut TaskHandle) -> NodeState {
    tokio::time::timeout(LIMIT, async {
        loop {
            match handle.status_rx.recv().await {
                Some(state @ (NodeState::Completed | NodeState::Failed | NodeState::Cancelled)) => {
                    break state;
                }
                Some(_) => continue,
                None => panic!("the status stream closed without a terminal state"),
            }
        }
    })
    .await
    .expect("the child must reach a terminal state")
}

/// The outcome of one scheduled call: whether it is an error and what the model was told.
fn settled(call: &ToolCall) -> (bool, String) {
    match call {
        ToolCall::Success { result, .. } => (result.is_error, result.output.clone()),
        ToolCall::Error { error, .. } => (true, error.clone()),
        ToolCall::Cancelled { reason, .. } => (true, reason.clone()),
        other => panic!("the call did not settle: {other:?}"),
    }
}

fn commit_all(permits: Vec<WorkPermit>) {
    permits.into_iter().for_each(WorkPermit::commit);
}

// ───────────────────────── AC4: funding and accounting ─────────────────────────

/// A background launch reserves the worst case of its request before the request
/// exists on the wire, and settles that reservation once, to the measured usage.
///
/// Red when: the reservation moves after dispatch (nothing is held while the
/// request is in flight), the settle is applied twice or not at all (used is not
/// the measured 18, reserved does not return to 0), or the owned launch spends
/// from a fresh account instead of the funding it was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_launch_reserves_its_whole_budget_before_it_starts_and_settles_once() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let lineage = LineageSet::seed(2);
    let call = owned_call(1, "conv-a", operator_origin(&lineage), true);
    let spec = routed_spec("ONE");

    let funding = rig.preflight(&call, &spec, None).expect("admitted");
    assert_eq!(rig.children().await, 0, "admission alone registers nothing");
    assert_eq!(rig.listener.requests(), 0);
    let idle = funding.spend.snapshot();
    assert_eq!((idle.reserved_tokens, idle.used_tokens), (0, 0));
    assert_eq!(idle.token_limit, Some(TIGHT_ALLOWANCE));

    let namespace = ProtectedNamespace::fresh();
    let mut handle = rig
        .launch_counted(
            &lineage,
            &funding,
            &namespace,
            spec,
            call.session_cancel.child_token(),
        )
        .await
        .expect("launched");

    // The request is on the wire and its reply is held open: the whole worst
    // case is already reserved on the funding, and nothing is settled yet.
    rig.gate.reached(1).await;
    assert_eq!(rig.listener.requests(), 1);
    let in_flight = funding.spend.snapshot();
    let held = in_flight.reserved_tokens;
    assert!(
        (ONE_REQUEST_FLOOR..TIGHT_ALLOWANCE).contains(&held),
        "the whole worst case is held while the request is in flight: {in_flight:?}"
    );
    assert_eq!(
        in_flight.used_tokens, 0,
        "nothing is settled before the reply"
    );
    assert_eq!(
        funding.spend.remaining().0,
        Some(TIGHT_ALLOWANCE - in_flight.reserved_tokens)
    );
    assert_eq!(lineage.remaining(), 1, "the launch took its unit");

    rig.gate.open();
    assert_eq!(await_terminal(&mut handle).await, NodeState::Completed);

    // Settled once, to what the provider measured: not twice, not left reserved.
    let measured = u64::from(USUAL_USAGE.0 + USUAL_USAGE.1);
    let after = funding.spend.snapshot();
    assert_eq!(after.reserved_tokens, 0, "the reservation was released");
    assert_eq!(
        after.used_tokens, measured,
        "charged once, at the measured usage"
    );
    assert_eq!(after.unmeasured_operations, 0);
    assert_eq!(
        funding.spend.remaining().0,
        Some(TIGHT_ALLOWANCE - measured)
    );
    assert_eq!(
        funding.summary(&handle.agent_id).tokens,
        Some(SpendFigure {
            unit: "tokens",
            spent: measured,
            limit: TIGHT_ALLOWANCE,
            basis: FigureBasis::Measured,
        })
    );
    assert_eq!(rig.ledger.rows.lock().len(), 1, "one receipt per operation");
}

/// A second child on the same allowance whose reservation would exceed what the
/// first leaves is refused before it sends anything, and what it asked for is
/// not left held. Once the first settles, the same launch fits (positive control).
///
/// Red when: the admission check is skipped (a second provider request appears),
/// a refused reservation stays held (reserved grows), or a successor is funded
/// with a fresh account instead of the one it continues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_exceeding_the_remaining_budget_is_refused_before_any_provider_request() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let lineage = LineageSet::seed(3);
    let call = owned_call(1, "conv-a", operator_origin(&lineage), true);

    let first_funding = rig
        .preflight(&call, &routed_spec("FIRST"), None)
        .expect("admitted");
    let mut first = rig
        .launch_counted(
            &lineage,
            &first_funding,
            &ProtectedNamespace::fresh(),
            routed_spec("FIRST"),
            call.session_cancel.child_token(),
        )
        .await
        .expect("launched");
    rig.gate.reached(1).await;
    let held = first_funding.spend.snapshot();
    assert!(held.reserved_tokens >= ONE_REQUEST_FLOOR);

    // The second child continues the same allowance: it is admitted to start
    // (nothing is spent yet), and the account it runs on is the first's.
    let second_funding = rig
        .preflight(&call, &routed_spec("SECOND"), Some(&first_funding))
        .expect("a successor is admitted while allowance remains");
    assert!(
        Arc::ptr_eq(&first_funding.spend, &second_funding.spend),
        "the successor continues the same account, never a fresh one"
    );
    let second_namespace = ProtectedNamespace::fresh();
    let mut second = rig
        .launch_counted(
            &lineage,
            &second_funding,
            &second_namespace,
            routed_spec("SECOND"),
            call.session_cancel.child_token(),
        )
        .await
        .expect("launched");
    assert_ne!(
        await_terminal(&mut second).await,
        NodeState::Completed,
        "the child that cannot fit does not run"
    );
    assert_eq!(
        rig.listener.requests(),
        1,
        "no provider request was made for the refused operation"
    );
    let spooled = rig
        .spool
        .read_full(second_namespace.spool_id())
        .await
        .unwrap_or_default();
    assert!(
        spooled.contains("not sent"),
        "the stop says nothing was sent: {spooled}"
    );
    assert_eq!(
        first_funding.spend.snapshot().reserved_tokens,
        held.reserved_tokens,
        "the refused reservation holds nothing"
    );
    assert_eq!(first_funding.spend.snapshot().used_tokens, 0);

    // Control: once the first operation settles, the same launch fits.
    rig.gate.open();
    assert_eq!(await_terminal(&mut first).await, NodeState::Completed);
    let third_funding = rig
        .preflight(&call, &routed_spec("THIRD"), Some(&second_funding))
        .expect("admitted");
    let mut third = rig
        .launch_counted(
            &lineage,
            &third_funding,
            &ProtectedNamespace::fresh(),
            routed_spec("THIRD"),
            call.session_cancel.child_token(),
        )
        .await
        .expect("launched");
    assert_eq!(await_terminal(&mut third).await, NodeState::Completed);
    assert_eq!(
        rig.listener.requests(),
        2,
        "the control reached the provider"
    );
    assert_eq!(
        first_funding.spend.snapshot().used_tokens,
        2 * u64::from(USUAL_USAGE.0 + USUAL_USAGE.1),
        "both operations that ran were charged to the one account"
    );
}

/// Siblings under one parent allowance are bounded by what the PARENT has left,
/// not only by their own limit: the reservation is held on every ancestor, a
/// refusal by an ancestor releases the sibling's own hold, and settlement frees
/// the ancestor for the next sibling.
///
/// Red when: a reservation is taken on the child only (the second sibling fits),
/// an ancestor's refusal leaves the child's hold in place, or settlement does not
/// reach the ancestor.
#[test]
fn siblings_under_one_parent_allowance_cannot_exceed_what_the_parent_has_left() {
    let policy =
        |tokens| ChildBudgetPolicy::new(Some(tokens), None, HashMap::new()).expect("a dimension");
    let parent = ChildSpend::new(&policy(5_000), None);
    let first = ChildSpend::new(&policy(10_000), Some(parent.clone()));
    let second = ChildSpend::new(&policy(10_000), Some(parent.clone()));
    let third = ChildSpend::new(&policy(10_000), Some(parent.clone()));

    let Ok(mut held) = first.reserve("fg", CHILD_MODEL, 1_000, 3_000) else {
        panic!("the first sibling fits under the parent");
    };
    assert_eq!(
        parent.snapshot().reserved_tokens,
        4_000,
        "the parent holds it too"
    );
    assert!(
        second.reserve("fg", CHILD_MODEL, 1_000, 3_000).is_err(),
        "the second sibling fits its own limit but not what the parent has left"
    );
    assert_eq!(
        second.snapshot().reserved_tokens,
        0,
        "its own hold was released"
    );
    assert_eq!(
        parent.snapshot().reserved_tokens,
        4_000,
        "and the parent's is unchanged"
    );

    held.settle(Some(&TokenUsage {
        tokens_in: 30,
        tokens_out: 5,
        parent_ctx: 0,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        reasoning_tokens: None,
    }));
    let after = parent.snapshot();
    assert_eq!((after.reserved_tokens, after.used_tokens), (0, 35));
    assert!(
        third.reserve("fg", CHILD_MODEL, 1_000, 3_000).is_ok(),
        "settlement returned the ancestor's room"
    );
}

// ───────────────────────── AC8e: lineage ─────────────────────────

/// A grandchild and a resumed child both count to the root lineage that started
/// the work, whatever origin their own call carries; when it is spent every
/// descendant is refused and nothing reseeds it.
///
/// Red when: a resumed attempt takes its lineage from its call's own origin
/// instead of the funding it continues (the fresh seed pays, the root does not),
/// a result-driven launch counts against another counter, or the batch is not
/// debited at reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grandchild_and_a_resumed_child_count_to_the_same_root_lineage() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let spec = routed_spec("ROOT");
    let root = LineageSet::seed(3);

    // The operator turn's child: its launch took one unit of the root.
    let parent_call = owned_call(1, "conv-a", operator_origin(&root), true);
    let child = rig.preflight(&parent_call, &spec, None).expect("admitted");
    commit_all(root.reserve(1).expect("the child's unit"));
    assert_eq!(root.remaining(), 2);

    // A grandchild, launched by work driven by that child's result.
    let grandchild_call = owned_call(
        1,
        "conv-a",
        WorkOrigin::Result(Some(child.lineage.clone())),
        true,
    );
    let scopes = grandchild_call
        .origin
        .reserve_launches(1)
        .expect("a result with a lineage may launch while it has units");
    assert!(matches!(scopes.as_slice(), [LaunchContext::Counted { .. }]));
    assert_eq!(root.remaining(), 1, "the grandchild counts to the root");
    let grandchild = rig
        .preflight(&grandchild_call, &spec, None)
        .expect("admitted");
    assert_eq!(
        grandchild.lineage.remaining(),
        1,
        "it carries the root, not a new counter"
    );
    assert!(
        !Arc::ptr_eq(&grandchild.spend, &child.spend),
        "own allowance, shared lineage"
    );

    // A resumed child, whose own call came from a fresh operator turn with a
    // generous seed of its own: it still counts to the lineage it continues.
    let fresh = LineageSet::seed(10);
    let resume_call = owned_call(1, "conv-a", operator_origin(&fresh), true);
    let resumed = rig
        .preflight(&resume_call, &spec, Some(&child))
        .expect("admitted");
    commit_all(
        resumed
            .lineage
            .reserve(1)
            .expect("the root has its last unit"),
    );
    assert_eq!(
        root.remaining(),
        0,
        "the resumed child spent the root's last unit"
    );
    assert_eq!(fresh.remaining(), 10, "the fresh seed was never charged");

    // Spent: every descendant, however it asks, is refused and nothing reseeds it.
    for origin in [
        WorkOrigin::Result(Some(child.lineage.clone())),
        WorkOrigin::Result(Some(grandchild.lineage.clone())),
        WorkOrigin::Result(Some(resumed.lineage.clone())),
    ] {
        assert_eq!(
            origin.reserve_launches(1).err(),
            Some(OwnedRefusal::Lineage)
        );
    }
    assert_eq!(
        WorkOrigin::Result(None).reserve_launches(1).err(),
        Some(OwnedRefusal::Lineage)
    );
    assert_eq!(root.remaining(), 0);
    assert_eq!(rig.children().await, 0, "no refusal started anything");
}

// ───────────────────────── AC8b: owner lifetime ─────────────────────────

/// Cancelling one owner's session cancels and drains the children launched under
/// it and releases their holds, refuses that owner any new admission, and leaves
/// another owner's live child running and admissible.
///
/// Scope: the supervisor's `shutdown_owner` is not reachable here (see the file
/// header); this witnesses the session-token tree the supervisor relies on, on the
/// real runner.
///
/// Red when: the runner stops deriving a child's cancellation from the token it
/// was launched under (A never ends), cancelling A reaches B, a cancelled child's
/// reservation is not settled before it publishes, or a cancelled session is
/// still admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_an_owner_drains_its_child_and_leaves_another_owners_child_running() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let (lineage_a, lineage_b) = (LineageSet::seed(2), LineageSet::seed(2));
    let call_a = owned_call(1, "conv-a", operator_origin(&lineage_a), true);
    let call_b = owned_call(2, "conv-b", operator_origin(&lineage_b), true);

    let funding_a = rig
        .preflight(&call_a, &routed_spec("OWNERA"), None)
        .expect("admitted");
    let funding_b = rig
        .preflight(&call_b, &routed_spec("OWNERB"), None)
        .expect("admitted");
    let mut child_a = rig
        .launch_counted(
            &lineage_a,
            &funding_a,
            &ProtectedNamespace::fresh(),
            routed_spec("OWNERA"),
            call_a.session_cancel.child_token(),
        )
        .await
        .expect("launched");
    let mut child_b = rig
        .launch_counted(
            &lineage_b,
            &funding_b,
            &ProtectedNamespace::fresh(),
            routed_spec("OWNERB"),
            call_b.session_cancel.child_token(),
        )
        .await
        .expect("launched");
    rig.gate.reached(2).await;
    assert_eq!(
        rig.listener.requests(),
        2,
        "both children are live at the provider"
    );

    call_a.session_cancel.cancel();
    assert_eq!(
        await_terminal(&mut child_a).await,
        NodeState::Cancelled,
        "the owner's cancellation ends its child"
    );
    assert_eq!(
        funding_a.spend.snapshot().reserved_tokens,
        0,
        "the cancelled child's hold was settled before it published"
    );

    // B is untouched: not cancelled, no terminal state, still admissible.
    assert!(!child_b.cancel.is_cancelled());
    while let Ok(state) = child_b.status_rx.try_recv() {
        assert!(
            !matches!(
                state,
                NodeState::Completed | NodeState::Failed | NodeState::Cancelled
            ),
            "another owner's child must keep running, saw {state:?}"
        );
    }
    assert_eq!(
        rig.preflight(&call_a, &routed_spec("OWNERA"), None).err(),
        Some(OwnedRefusal::Stale),
        "the cancelled session is admitted nothing more"
    );
    rig.preflight(&call_b, &routed_spec("OWNERB"), None)
        .expect("the other owner is still admitted");

    rig.gate.open();
    assert_eq!(await_terminal(&mut child_b).await, NodeState::Completed);
}

// ───────────────────────── AC8a: namespace and spool ─────────────────────────

/// An owned child's output lives only in its protected spool file under the
/// private spool id; no other name it has (display handle, alias, attempt id,
/// another namespace's id) reaches it, and the three names are unrelated.
///
/// Red when: protected ids are spooled beside ordinary ones (the file appears at
/// the ordinary location), the names derive from one another or from the attempt,
/// or the ordinary directory answers for a protected id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_owned_childs_output_lives_only_under_its_private_spool_id() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let (namespace, handle) = rig.finished_owned_child("NS").await;
    let other = ProtectedNamespace::fresh();
    let spool_id = namespace.spool_id().to_owned();

    assert_eq!(
        handle.task_id, spool_id,
        "the child spools under its private id"
    );
    assert!(
        rig.spool
            .read_full(&spool_id)
            .await
            .expect("the owner's id reads")
            .contains("ANSWER-NS")
    );
    assert!(
        !rig.spool_dir.join(format!("{spool_id}.out")).exists(),
        "protected output is not written where an ordinary id would find it"
    );
    for guess in [
        namespace.handle().as_str(),
        namespace.alias(),
        handle.agent_id.as_str(),
        other.spool_id(),
        "owned-s-",
        "ANSWER-NS",
    ] {
        assert!(
            rig.spool.read_full(guess).await.is_err(),
            "{guess} must not reach another child's output"
        );
        assert!(
            rig.spool.pread(guess, 0, 64).await.is_err(),
            "{guess} (range)"
        );
    }

    // Three unrelated random names, all classified as reserved before any lookup.
    let nonce = |id: &str| id["owned-x-".len()..].to_owned();
    let names = [
        namespace.handle().as_str(),
        namespace.alias(),
        namespace.spool_id(),
    ];
    for name in names {
        assert!(ProtectedNamespace::is_reserved(name));
        assert!(ProtectedNamespace::is_reserved(&name.to_ascii_uppercase()));
    }
    assert_ne!(nonce(names[0]), nonce(names[1]));
    assert_ne!(nonce(names[1]), nonce(names[2]));
    assert_ne!(nonce(names[0]), nonce(names[2]));
    assert!(
        !names
            .iter()
            .any(|name| name.contains(handle.agent_id.as_str()))
    );
    assert_ne!(namespace.handle(), other.handle());
    assert!(!ProtectedNamespace::is_reserved(handle.agent_id.as_str()));
}

/// `read_task_output` without an owner scope answers every protected name, real
/// or invented, with one uniform denial and no byte of the output; path-shaped
/// ids never leave the spool directory's own level; an ordinary id still reads.
///
/// Red when: the reserved-id classification is removed from the read entry (the
/// protected file is served), the path guard is removed (`protected/<id>` is
/// served), or a denial differs between an existing and an invented id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_task_output_denies_every_protected_name_uniformly_and_still_serves_ordinary_ids() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let (namespace, owned) = rig.finished_owned_child("SECRET").await;
    let invented = format!("owned-h-{}", "0".repeat(32));
    let reserved = [
        namespace.spool_id().to_owned(),
        namespace.handle().as_str().to_owned(),
        namespace.alias().to_owned(),
        namespace.spool_id().to_ascii_uppercase(),
        invented,
    ];

    let mut denials = Vec::new();
    for id in &reserved {
        for range in [None, Some("0-1000")] {
            let mut input = json!({ "task_id": id });
            if let Some(range) = range {
                input["range"] = json!(range);
            }
            let result = rig.call("read_task_output", input).await;
            assert!(result.is_error, "{id} {range:?} must be denied");
            assert!(
                !result.content.contains("ANSWER-SECRET"),
                "no byte of the protected output is served for {id}: {}",
                result.content
            );
            denials.push(result.content);
        }
    }
    assert!(
        denials.windows(2).all(|pair| pair[0] == pair[1]),
        "an existing and an invented id are denied identically: {denials:?}"
    );

    // Path-shaped ids cannot step into the protected directory from the ordinary level.
    for path in [
        format!("owned-spool/{}", namespace.spool_id()),
        format!("../owned-spool/{}", namespace.spool_id()),
        format!("./{}", namespace.spool_id()),
    ] {
        assert!(names_a_path(&path), "{path}");
        let result = rig
            .call("read_task_output", json!({ "task_id": path }))
            .await;
        assert!(result.is_error, "{path}");
        assert!(
            !result.content.contains("ANSWER-SECRET"),
            "{path}: {}",
            result.content
        );
    }

    // Control: an ordinary foreground child's output is read exactly as before.
    let mut ordinary = rig.launch_ordinary("PLAIN").await;
    assert_eq!(await_terminal(&mut ordinary).await, NodeState::Completed);
    assert!(!ProtectedNamespace::is_reserved(&ordinary.task_id));
    let read = rig
        .call("read_task_output", json!({ "task_id": ordinary.task_id }))
        .await;
    assert!(!read.is_error, "{}", read.content);
    assert!(read.content.contains("ANSWER-PLAIN"), "{}", read.content);
    drop(owned);
}

/// A `task` call that names a protected id is a follow-up, classified before any
/// join, lookup or spawn: without an owner scope it launches nothing, spends
/// nothing and gets the same uniform denial as a read, even when it also asks
/// for `background` or carries a fresh prompt.
///
/// Red when: the protected-id classification is removed from `task` (the call
/// falls into the blocking path and starts a child: a provider request and a
/// registration appear) or the denial is not the read's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_naming_a_protected_id_launches_nothing_and_is_denied_like_a_read() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let (namespace, owned) = rig.finished_owned_child("KEPT").await;
    let denial = rig
        .call(
            "read_task_output",
            json!({ "task_id": format!("owned-h-{}", "f".repeat(32)) }),
        )
        .await
        .content;
    let (children, requests) = (rig.children().await, rig.listener.requests());

    for id in [
        namespace.handle().as_str().to_owned(),
        namespace.alias().to_owned(),
        namespace.spool_id().to_owned(),
        format!("owned-a-{}", "1".repeat(32)),
    ] {
        for extra in [json!({}), json!({ "background": true })] {
            let mut input = json!({
                "description": "follow up",
                "prompt": "CHILDMARK-NEVER say more",
                "task_id": id,
            });
            input
                .as_object_mut()
                .expect("an object")
                .extend(extra.as_object().expect("an object").clone());
            let result = rig.call("task", input).await;
            assert!(result.is_error, "{id}");
            assert_eq!(result.content, denial, "{id}: the one uniform denial");
        }
    }
    assert_eq!(rig.children().await, children, "nothing was registered");
    assert_eq!(
        rig.listener.requests(),
        requests,
        "no provider request was made"
    );
    drop(owned);
}

// ───────────────────────── AC4/AC8: refusals ─────────────────────────

/// A refused owned launch starts nothing and spends nothing: an unprovable
/// parent route, a cancelled session and a result without a lineage are refused
/// at preflight with no registration and no request; a launch refused before its
/// effect gives its lineage unit back; a request that cannot fit its allowance is
/// never sent, writes no receipt and leaves nothing held.
///
/// Red when: any preflight refusal registers or reserves, the pre-effect refund
/// is removed (the unit is lost), or a refused request leaves its reservation
/// held or writes a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_launches_nothing_and_spends_nothing() {
    let rig = Rig::new(Some(TIGHT_ALLOWANCE)).await;
    let lineage = LineageSet::seed(2);
    let spec = routed_spec("REFUSED");

    let unproven = owned_call(1, "conv-a", operator_origin(&lineage), false);
    let cancelled = owned_call(1, "conv-a", operator_origin(&lineage), true);
    cancelled.session_cancel.cancel();
    let orphan = owned_call(1, "conv-a", WorkOrigin::Result(None), true);
    let unseeded = owned_call(
        1,
        "conv-a",
        WorkOrigin::Operator(Arc::new(OnceLock::new())),
        true,
    );
    for (call, refusal) in [
        (&unproven, OwnedRefusal::Route),
        (&cancelled, OwnedRefusal::Stale),
        (&orphan, OwnedRefusal::Lineage),
        (&unseeded, OwnedRefusal::Lineage),
    ] {
        assert_eq!(rig.preflight(call, &spec, None).err(), Some(refusal));
        assert_eq!(rig.children().await, 0, "{refusal:?} registered nothing");
        assert_eq!(rig.listener.requests(), 0, "{refusal:?} made a request");
        assert_eq!(lineage.remaining(), 2, "{refusal:?} spent a unit");
    }
    let admitted = owned_call(1, "conv-a", operator_origin(&lineage), true);
    let funding = rig
        .preflight(&admitted, &spec, None)
        .expect("the same call with a provable route is admitted");

    // Refused before its effect: the funding is not an owned funding, so no
    // child starts, and the unit taken for it comes back.
    let permit = lineage
        .reserve(1)
        .expect("one unit")
        .pop()
        .expect("a permit");
    let refused = scope_launch(
        LaunchContext::Counted {
            lineage: lineage.clone(),
            permit,
            attachment: Some(Box::new(7_u8)),
        },
        rig.runner.launch(
            routed_spec("REFUSED"),
            CancellationToken::new(),
            None,
            AgentId::new(),
        ),
    )
    .await;
    assert!(
        refused.is_err(),
        "an attachment that is no funding is refused"
    );
    assert_eq!(lineage.remaining(), 2, "no effect, so the unit came back");
    assert_eq!(rig.children().await, 0);
    assert_eq!(rig.listener.requests(), 0);
    let untouched = funding.spend.snapshot();
    assert_eq!((untouched.reserved_tokens, untouched.used_tokens), (0, 0));

    // An allowance too small for any request: the child starts, its request is
    // refused at admission, and the account is exactly as it was.
    let tiny = Rig::new(Some(1_000)).await;
    let tiny_lineage = LineageSet::seed(1);
    let tiny_call = owned_call(1, "conv-a", operator_origin(&tiny_lineage), true);
    let tiny_funding = tiny
        .preflight(&tiny_call, &spec, None)
        .expect("a positive allowance is admitted to start");
    let mut child = tiny
        .launch_counted(
            &tiny_lineage,
            &tiny_funding,
            &ProtectedNamespace::fresh(),
            spec,
            CancellationToken::new(),
        )
        .await
        .expect("launched");
    assert_ne!(await_terminal(&mut child).await, NodeState::Completed);
    assert_eq!(tiny.listener.requests(), 0, "the request was never sent");
    assert!(tiny.ledger.rows.lock().is_empty(), "and wrote no receipt");
    let account = tiny_funding.spend.snapshot();
    assert_eq!((account.reserved_tokens, account.used_tokens), (0, 0));
    assert_eq!(tiny_funding.spend.remaining().0, Some(1_000));
}

// ───────────────────────── AC7: no owner scope ─────────────────────────

/// With no owner scope a `background: true` call is refused: nothing is
/// registered, no provider request is made, nothing is charged. A foreground
/// `task` through the same scheduler, adapter and provider runs exactly as it
/// always has and returns the child's answer.
///
/// Red when: the refusal is removed so the background call runs as a blocking one
/// (a provider request and a registration appear), or the foreground call changes
/// behaviour.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_an_owner_scope_background_is_refused_and_foreground_runs_as_before() {
    let rig = Rig::new(None).await;
    rig.gate.open();
    let source = || ApprovalSource::ForegroundTurn {
        conversation_id: CONVERSATION.into(),
    };
    let request = |id: &str, input: Value| ToolCallRequest {
        id: id.into(),
        tool_name: "task".into(),
        input,
    };

    let refused = rig
        .scheduler
        .clone()
        .schedule(
            source(),
            vec![request(
                "tc-bg",
                json!({"description": "later", "prompt": "CHILDMARK-BG work", "background": true}),
            )],
            CancellationToken::new(),
            None,
        )
        .await;
    let (is_error, text) = settled(&refused[0]);
    assert!(is_error, "{text}");
    assert!(text.contains("not available"), "{text}");
    assert_eq!(
        rig.listener.requests(),
        0,
        "no child asked a provider anything"
    );
    assert_eq!(rig.children().await, 0, "no child was registered");
    assert!(rig.ledger.rows.lock().is_empty());

    let foreground = rig
        .scheduler
        .clone()
        .schedule(
            source(),
            vec![request(
                "tc-fg",
                json!({"description": "now", "prompt": "CHILDMARK-FG work"}),
            )],
            CancellationToken::new(),
            None,
        )
        .await;
    let (is_error, text) = settled(&foreground[0]);
    assert!(!is_error, "{text}");
    assert!(text.contains("ANSWER-FG"), "{text}");
    assert_eq!(rig.listener.requests(), 1);
}

/// A host that starts no background work says why: a `background: true` call is
/// refused with that reason and launches nothing; the same host's foreground call
/// is unaffected, and so is a background-looking call that is not one.
///
/// Red when: the host refusal is ignored (the call runs, a request is made) or
/// the foreground call is refused too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_refuses_background_work_refuses_only_background_calls() {
    let rig = Rig::new(None).await;
    rig.gate.open();
    let host = BackgroundHost::Refused("ask is one-shot");

    let Err(ToolError::ExecutionFailed(reason)) = rig
        .invoke(
            json!({"description": "later", "prompt": "CHILDMARK-BG work", "background": true}),
            Some(&host),
        )
        .await
    else {
        panic!("a background call on a refusing host must be refused");
    };
    assert!(reason.contains("ask is one-shot"), "{reason}");
    assert_eq!(rig.listener.requests(), 0);
    assert_eq!(rig.children().await, 0);

    for input in [
        json!({"description": "now", "prompt": "CHILDMARK-FG work"}),
        json!({"description": "now", "prompt": "CHILDMARK-FG work", "background": false}),
    ] {
        let result = rig
            .invoke(input, Some(&host))
            .await
            .expect("a foreground call is not refused");
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("ANSWER-FG"), "{}", result.content);
    }
    assert_eq!(rig.listener.requests(), 2);
}

/// Work driven by a result may not run unmetered or renew its own authority: a
/// foreground launch whose origin is a result without a lineage is refused before
/// the legacy path with nothing started; with a lineage each launch takes one unit
/// and the one past the end is refused with no further request; an operator turn
/// is ordinary, unmetered, and never seeds a lineage by launching.
///
/// Red when: the `Result(None)` arm is removed (the launch runs unmetered), a
/// result-driven launch is not debited, or an operator launch seeds or spends one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_driven_foreground_launch_spends_its_lineage_and_an_operator_launch_does_not() {
    let rig = Rig::new(None).await;
    rig.gate.open();
    let input = || json!({"description": "work", "prompt": "CHILDMARK-RES work"});

    let orphan = BackgroundHost::Owned(owned_call(1, "conv-a", WorkOrigin::Result(None), true));
    let result = rig
        .invoke(input(), Some(&orphan))
        .await
        .expect("the refusal is a tool result");
    assert!(result.is_error);
    assert!(result.content.contains("refused"), "{}", result.content);
    assert_eq!(rig.listener.requests(), 0, "nothing was started");
    assert_eq!(rig.children().await, 0);

    let lineage = LineageSet::seed(1);
    let driven = BackgroundHost::Owned(owned_call(
        1,
        "conv-a",
        WorkOrigin::Result(Some(lineage.clone())),
        true,
    ));
    let first = rig
        .invoke(input(), Some(&driven))
        .await
        .expect("a result with units left may launch");
    assert!(!first.is_error, "{}", first.content);
    assert!(first.content.contains("ANSWER-RES"), "{}", first.content);
    assert_eq!(lineage.remaining(), 0, "the launch took its unit");
    assert_eq!(rig.listener.requests(), 1);
    let second = rig
        .invoke(input(), Some(&driven))
        .await
        .expect("the refusal is a tool result");
    assert!(second.is_error, "{}", second.content);
    assert!(second.content.contains("refused"), "{}", second.content);
    assert_eq!(
        rig.listener.requests(),
        1,
        "the refused launch made no request"
    );

    let cell = Arc::new(OnceLock::new());
    let operator = BackgroundHost::Owned(owned_call(
        1,
        "conv-a",
        WorkOrigin::Operator(cell.clone()),
        true,
    ));
    for _ in 0..2 {
        let result = rig
            .invoke(input(), Some(&operator))
            .await
            .expect("operator work is never refused");
        assert!(!result.is_error, "{}", result.content);
    }
    assert!(
        cell.get().is_none(),
        "a foreground launch never seeds a lineage"
    );
    assert_eq!(rig.listener.requests(), 3);
}

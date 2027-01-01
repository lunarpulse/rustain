//! Story 28.6 review fixes, witnesses E1 and E2: a model request that a real daemon turn makes
//! is metered against the room the conversation is bound to.
//!
//! Every test drives `DaemonTurnRuntime::drive_turn` (the daemon's own turn spawn site) over the
//! real `ProviderRouter`, with the room made through `RoomHost::create`. The endpoints behind
//! the router count the requests that reach them and answer with scripted usage. The cases are
//! a direct operator turn, a turn a naming set going, a blocking child the `task` tool starts,
//! and one failover attempt of the foreground route.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::stream::BoxStream;
use parking_lot::Mutex;
use rustain::adapters::agent_registry::AgentRegistry;
use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use rustain::adapters::daemon::runtime::DaemonTurnRuntime;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{
    NoOpApprovalPersistence, NoOpContext, NoOpPersona, NoOpToolSet, NoOpUsageLedger,
};
use rustain::adapters::provider::{ProviderRegistry, ProviderRouter};
use rustain::adapters::shared_room::{Budget, EntryHash, Hash32, NewRoom, RoomHost, RoomTool};
use rustain::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use rustain::domain::clock::{MockClock, SystemClock};
use rustain::domain::errors::{PermissionError, ProviderError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::capability_registry::RegisteredCapability;
use rustain::domain::models::conversation_delivery::WriterLease;
use rustain::domain::models::failover::{FailoverRouteConfig, ModelTarget};
use rustain::domain::models::pricing::PricingConfig;
use rustain::domain::models::usage::UsageInfo;
use rustain::domain::models::{
    AgentId, AppConfig, CapabilityId, CapabilityToken, ChannelKind, CompletionOptions,
    Conversation, FileOperation, Message, ModelCapability, ModelDescriptor, NoticeLevel,
    PathAccessType, PermissionMode, ProviderDescriptor, RoomPrincipal, SandboxPolicy, StopReason,
    StreamChunk, ToolDefinition, ToolResult, TrustTier, TurnOrigin,
};
use rustain::domain::ports::{
    AuthorityProvider, ProbeOutcome, ProviderInfoPort, SecurityPort, StreamingProvider,
    SubagentRunner, ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::runtime::room_dispatch::{RoomWork, with_cause};
use rustain::infrastructure::subagent::{NodeTree, SubagentSpool};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const SESSION: &str = "session-kira";

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

fn observed(input: u32, output: u32) -> UsageInfo {
    UsageInfo {
        input_tokens: input,
        output_tokens: output,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
        reasoning_tokens: None,
        counters_observed: true,
    }
}

// ── the endpoints behind the router ─────────────────────────────────────────────────────────

enum Reply {
    /// An answer: text, then usage, then the terminal.
    Say(UsageInfo),
    /// A call of the `task` tool, then usage, then the tool-use terminal.
    Task(UsageInfo),
    /// The connection was never made: the failover class that proves nothing was sent.
    Down,
}

/// A provider that counts what reaches it and answers from a script, then with a small answer.
struct Endpoint {
    id: &'static str,
    requests: AtomicUsize,
    script: Mutex<VecDeque<Reply>>,
    models: Mutex<Vec<String>>,
}

impl Endpoint {
    fn new(id: &'static str, script: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            id,
            requests: AtomicUsize::new(0),
            script: Mutex::new(script.into()),
            models: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StreamingProvider for Endpoint {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.models.lock().push(options.model.clone());
        let reply = self
            .script
            .lock()
            .pop_front()
            .unwrap_or(Reply::Say(observed(1, 1)));
        let chunks = match reply {
            Reply::Down => return Err(ProviderError::ConnectFailed("down".to_owned())),
            Reply::Say(usage) => vec![
                StreamChunk::Text {
                    content: "an answer".to_owned(),
                    parent_tool_use_id: None,
                },
                StreamChunk::Usage {
                    usage,
                    session_id: None,
                },
                StreamChunk::provider_terminal(StopReason::EndTurn),
            ],
            Reply::Task(usage) => vec![
                StreamChunk::ToolUse {
                    id: "call-1".to_owned(),
                    name: "task".to_owned(),
                    input: json!({"description": "look", "prompt": "child work"}),
                },
                StreamChunk::Usage {
                    usage,
                    session_id: None,
                },
                StreamChunk::provider_terminal(StopReason::ToolUse),
            ],
        };
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        self.id.to_owned()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        ["m", "m2"]
            .into_iter()
            .map(|model| ModelDescriptor {
                model_id: model.to_owned(),
                display_name: model.to_owned(),
                provider_id: self.id.to_owned(),
                context_window: 1_000_000,
                capabilities: HashSet::from([ModelCapability::ToolUse]),
                pricing_tier: None,
                stale: false,
                wire_model_id: None,
                reasoning: None,
            })
            .collect()
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
        Ok(ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

// ── ports of the daemon's composition ───────────────────────────────────────────────────────

struct Yolo;

#[async_trait]
impl SecurityPort for Yolo {
    fn check_blocklist(&self, _command: &str) -> Result<(), PermissionError> {
        Ok(())
    }
    fn check_workspace_access(
        &self,
        _path: &Path,
        _op: FileOperation,
    ) -> Result<PathAccessType, PermissionError> {
        Ok(PathAccessType::Workspace)
    }
    fn current_mode(&self) -> PermissionMode {
        PermissionMode::Yolo
    }
    fn set_mode(&self, _mode: PermissionMode) {}
}

/// What a child may use: nothing.
struct NoTools;

#[async_trait]
impl ToolSetPort for NoTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }
    async fn execute(
        &self,
        tool_name: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, rustain::domain::errors::ToolError> {
        Err(rustain::domain::errors::ToolError::NotFound(
            tool_name.to_owned(),
        ))
    }
}

/// The same wrapper startup hands the `SubagentProvider` (registry and router).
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
    fn set_active_provider(&self, provider_id: &str) -> Result<(), ProviderError> {
        self.router.set_active(provider_id)
    }
    fn now_unix(&self) -> i64 {
        chrono::Utc::now().timestamp()
    }
    fn today_start_unix_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

fn store_identity(data: &Path) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

fn rate() -> PricingConfig {
    PricingConfig {
        input_per_million: 0.5,
        output_per_million: 0.5,
        cache_creation_per_million: None,
        cache_read_per_million: None,
        reasoning_per_million: None,
    }
}

// ── the daemon under test ───────────────────────────────────────────────────────────────────

struct Rig {
    runtime: Arc<DaemonTurnRuntime>,
    host: Arc<RoomHost>,
    conversation: tokio::sync::Mutex<Conversation>,
    _data: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    _registration: Box<dyn std::any::Any + Send>,
}

/// A daemon whose router serves `endpoints` (the first is active), over a room of `budget`
/// where this host's agent has the own limit `own`. `tweak` shapes the configuration.
async fn rig(
    endpoints: &[Arc<Endpoint>],
    budget: Budget,
    own: Budget,
    tweak: impl FnOnce(&mut AppConfig),
) -> Rig {
    let data = tempfile::tempdir().expect("data dir");
    let workspace = tempfile::tempdir().expect("workspace");
    store_identity(data.path());
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    config.model = "m".to_owned();
    config.pricing = [
        ("p/m".to_owned(), rate()),
        ("anthropic/m".to_owned(), rate()),
    ]
    .into();
    tweak(&mut config);
    let config = Arc::new(ArcSwap::from_pointee(config));
    let host = Arc::new(RoomHost::new(
        data.path().to_path_buf(),
        Arc::clone(&config),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ));
    host.create(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Spend room".to_owned(),
            topic: "keep count".to_owned(),
            budget,
            own_limit: own,
        },
    )
    .expect("the room is made through the create door");

    let router = Arc::new(ProviderRouter::new(endpoints[0].id.to_owned()));
    let registry = Arc::new(ProviderRegistry::new());
    for endpoint in endpoints {
        router.register(endpoint.clone());
        registry.register_arc(endpoint.clone());
    }
    let info: Arc<dyn ProviderInfoPort> = Arc::new(WorldInfo {
        router: router.clone(),
        registry,
    });

    let storage = Arc::new(FileSystemStorage::with_workspace_root(
        rustain::infrastructure::paths::sessions_dir(workspace.path()),
        workspace.path().to_path_buf(),
    ));
    let security: Arc<dyn SecurityPort> = Arc::new(Yolo);
    let child_tools: Arc<dyn ToolSetPort> = Arc::new(NoTools);
    let child_approval = ApprovalRuntime::new(64, Arc::new(NoOpApprovalPersistence));
    let child_scheduler = ToolScheduler::new(
        security.clone(),
        child_tools.clone(),
        child_approval.clone(),
        64,
    );
    let (bus, _events) = EventBus::new(1024);
    let node_tree = Arc::new(NodeTree::new());
    let spool = Arc::new(
        SubagentSpool::new(workspace.path().join("spool"))
            .await
            .expect("spool"),
    );
    let root = CapabilityToken::r1_root(AgentId::root());
    let authority: Arc<dyn AuthorityProvider> = Arc::new(
        rustain::adapters::authority::InProcessAuthorityProvider::new(Arc::new(
            AuthorityLedger::new(root.clone(), Arc::new(SystemClock::default())),
        )),
    );
    let runner = Arc::new(InProcessSubagentRunner::new(
        router.clone() as Arc<dyn StreamingProvider>,
        storage.clone(),
        security.clone(),
        child_tools,
        child_approval,
        child_scheduler,
        Arc::new(bus),
        node_tree.clone(),
        Arc::new(tokio::sync::RwLock::new(SandboxPolicy::Permissive)),
        spool.clone(),
        authority.clone(),
        root.clone(),
    ));
    let subagent = Arc::new(
        SubagentProvider::new(
            runner as Arc<dyn SubagentRunner>,
            node_tree,
            Arc::new(tokio::sync::RwLock::new(AgentRegistry::new())),
            info,
            spool,
        )
        .with_live_failover(Arc::clone(&config)),
    );
    subagent.set_authority(authority, root).await;
    let composite = Arc::new(CompositeToolsetAdapter::new(
        Arc::new(NoOpToolSet) as Arc<dyn ToolSetPort>,
        Vec::new(),
        Vec::new(),
        true,
        None,
        None,
        Some(subagent),
    ));
    let room_tool = Arc::new(RoomTool::new());
    assert!(room_tool.bind_host(host.clone()));
    assert!(composite.set_room_tool(room_tool));
    let registration = composite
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
                    "prompt": {"type": "string"}
                },
                "required": ["description", "prompt"]
            }),
            parallel_safe: true,
        })
        .await
        .expect("register the task capability");

    let tools: Arc<dyn ToolSetPort> = composite;
    let approval = ApprovalRuntime::new(64, Arc::new(NoOpApprovalPersistence));
    let tool_scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval.clone(), 64);
    let runtime = Arc::new(DaemonTurnRuntime {
        daily: None,
        hooks: None,
        recipient_context: Arc::new(Default::default()),
        provider: router,
        app_config: config,
        security,
        tools,
        tool_scheduler,
        persona: Arc::new(NoOpPersona),
        context_assembler: Arc::new(ArcSwap::from_pointee(None)),
        context: Arc::new(ArcSwap::from_pointee(
            Arc::new(NoOpContext) as Arc<dyn rustain::domain::ports::ContextPort>
        )),
        storage,
        fs_storage: Arc::new(FileSystemStorage::with_workspace_root(
            rustain::infrastructure::paths::sessions_dir(workspace.path()),
            workspace.path().to_path_buf(),
        )),
        usage_ledger: Arc::new(NoOpUsageLedger),
        telemetry: rustain::infrastructure::telemetry::ActiveRatioWindow::new_in_memory(),
        plan_injector: Arc::new(
            rustain::domain::services::plan_mode_injector::DefaultPlanInjector::new(),
        ),
        approval,
        workspace: workspace.path().to_path_buf(),
        #[cfg(feature = "mcp")]
        mcp_task_runtimes: Vec::new(),
    });
    Rig {
        runtime,
        host,
        conversation: tokio::sync::Mutex::new(Conversation {
            id: SESSION.to_owned(),
            ..Default::default()
        }),
        _data: data,
        _workspace: workspace,
        _registration: Box::new(registration),
    }
}

impl Rig {
    /// One turn through the daemon's own spawn site, run to its end.
    async fn turn(&self, origin: TurnOrigin) {
        drop(self.turn_events(origin).await);
    }

    /// The same, and every event the turn published, in order.
    async fn turn_events(&self, origin: TurnOrigin) -> Vec<AppEvent> {
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut conversation = self.conversation.lock().await;
        let handle = self
            .runtime
            .drive_turn(
                "please".to_owned(),
                ChannelKind::Terminal,
                &mut conversation,
                &tx,
                origin,
                CancellationToken::new(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(60), handle)
            .await
            .expect("the turn ends")
            .expect("the turn task does not panic");
        drop(tx);
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            seen.push(event);
        }
        seen
    }

    fn account(&self) -> std::sync::Arc<rustain::adapters::shared_room::RoomAccount> {
        self.host
            .room_gate(SESSION)
            .expect("reads")
            .expect("a metered room")
            .account
    }

    fn settled(&self) -> (u64, Option<u64>) {
        let settled = self.account().reading().settled;
        (settled.tokens, settled.cost_micros)
    }

    /// The barrier after a settlement: the report of the new total reached the room.
    async fn reported(&self) {
        let account = self.account();
        tokio::time::timeout(Duration::from_secs(30), async {
            while account.unpublished().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the settlement is reported");
    }
}

fn a_naming() -> EntryHash {
    EntryHash::from_hash(Hash32::of(b"a naming"))
}

fn room_turn(rig: &Rig) -> TurnOrigin {
    let room = rig
        .host
        .room_gate(SESSION)
        .expect("reads")
        .expect("a metered room")
        .room;
    TurnOrigin::Room {
        principal: RoomPrincipal::new(&room.to_hex()).expect("a principal"),
    }
}

// ── the direct turn ─────────────────────────────────────────────────────────────────────────

/// A turn the operator typed is priced as the provider the router delegates to, and the own
/// limit of the session holds against what the next turn would reserve.
///
/// Red when: the request is priced as the router's own id (`router/m` has no price, so the
/// money limit refuses the very first turn), or the turn is not metered at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_turn_through_the_router_is_priced_by_its_serving_provider_and_counted() {
    let endpoint = Endpoint::new("p", vec![Reply::Say(observed(35_000, 1_000))]);
    let own = Budget {
        tokens: Some(40_000),
        cost_micros: Some(1_000_000),
    };
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(1_000_000),
        own,
        |_| {},
    )
    .await;

    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        endpoint.count(),
        1,
        "the money limit is kept on the serving route, not refused for want of a price \
         (models seen: {:?})",
        endpoint.models.lock()
    );
    rig.reported().await;
    let (spent, cost) = rig.settled();
    assert_eq!(spent, 36_000, "what the endpoint measured, once");
    assert!(cost.is_some_and(|micros| micros > 0), "{cost:?}");

    // What is left of the own limit cannot hold another request: it never reaches the endpoint.
    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        endpoint.count(),
        1,
        "an empty request log, not an absent receipt"
    );
    assert_eq!(rig.settled().0, 36_000, "a refused request spends nothing");
}

/// The sentences a refused turn showed the operator.
fn notices(events: &[AppEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::SystemNotice {
                level: NoticeLevel::Error,
                message,
                ..
            } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// A request the own limit refuses ends the turn with the sentence that says so, not with an
/// empty page.
///
/// Red when: the refusal is swallowed, or replaced by a failover sentence that does not name
/// the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_the_own_limit_refuses_is_said_in_words() {
    let endpoint = Endpoint::new("p", vec![]);
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(1_000_000),
        tokens(10),
        |_| {},
    )
    .await;
    let events = rig.turn_events(TurnOrigin::Interactive).await;
    assert_eq!(endpoint.count(), 0, "nothing was sent");
    let said = notices(&events);
    assert!(
        said.iter()
            .any(|line| line.contains("Your room limit is reached; nothing was sent.")),
        "{said:?} in {events:?}"
    );
}

/// A wake the room's stop refuses ends with the sentence that says the room stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_the_room_stop_refuses_is_said_in_words() {
    let endpoint = Endpoint::new("p", vec![Reply::Say(observed(5_000, 1_000))]);
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(6_000),
        tokens(1_000_000),
        |_| {},
    )
    .await;
    rig.turn(TurnOrigin::Interactive).await;
    rig.reported().await;
    let origin = room_turn(&rig);
    let events = with_cause(RoomWork::Named(a_naming()), rig.turn_events(origin)).await;
    assert_eq!(endpoint.count(), 1, "nothing more was sent");
    let said = notices(&events);
    assert!(
        said.iter()
            .any(|line| line.contains("The room budget is reached; nothing was sent.")),
        "{said:?} in {events:?}"
    );
}

// ── the turn a naming set going ─────────────────────────────────────────────────────────────

/// A turn a naming wakes is refused once the room's budget is reached; the operator's own turn
/// in the same room still runs while the own limit allows it.
///
/// Red when: the cause the room declared is lost at the spawn site (the wake runs as direct
/// work), or the room's stop is not judged at dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_room_wake_turn_is_stopped_with_the_room_and_the_operators_turn_is_not() {
    let endpoint = Endpoint::new("p", vec![Reply::Say(observed(5_000, 1_000))]);
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(6_000),
        tokens(1_000_000),
        |_| {},
    )
    .await;

    rig.turn(TurnOrigin::Interactive).await;
    rig.reported().await;
    assert_eq!(endpoint.count(), 1);
    assert_eq!(rig.settled().0, 6_000, "the room's whole budget");

    let origin = room_turn(&rig);
    with_cause(RoomWork::Named(a_naming()), rig.turn(origin)).await;
    assert_eq!(
        endpoint.count(),
        1,
        "the room stopped: nothing the room set going reaches the provider"
    );

    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        endpoint.count(),
        2,
        "the operator's own instruction still runs"
    );
}

// ── the blocking child ──────────────────────────────────────────────────────────────────────

/// A child the `task` tool starts inside a turn spends the same allowance as the turn.
///
/// Red when: the room scope does not reach the child (its request is not counted and not
/// refused), or the child is priced as the router.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocking_child_started_by_the_task_tool_spends_the_turns_allowance() {
    // The parent asks for the child and spends 4 000; the child spends 3 000; the parent's
    // second request spends 100.
    let endpoint = Endpoint::new(
        "p",
        vec![
            Reply::Task(observed(3_000, 1_000)),
            Reply::Say(observed(2_000, 1_000)),
            Reply::Say(observed(60, 40)),
        ],
    );
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(1_000_000),
        tokens(1_000_000),
        |_| {},
    )
    .await;
    rig.turn(TurnOrigin::Interactive).await;
    rig.reported().await;
    assert_eq!(endpoint.count(), 3, "parent, child, parent");
    assert_eq!(
        rig.settled().0,
        4_000 + 3_000 + 100,
        "the child's request is the session's spend"
    );
}

/// The same turn when what is left cannot hold the child's request: the child sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocking_child_at_the_own_limit_sends_nothing() {
    let endpoint = Endpoint::new("p", vec![Reply::Task(observed(35_000, 1_500))]);
    let rig = rig(
        std::slice::from_ref(&endpoint),
        tokens(1_000_000),
        tokens(40_000),
        |_| {},
    )
    .await;
    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        endpoint.count(),
        1,
        "the parent's request only: 3 500 tokens are left, a child needs more"
    );
}

// ── one failover attempt ────────────────────────────────────────────────────────────────────

/// A foreground turn whose primary does not open fails over once. The attempt that failed is
/// charged in full, the attempt that answered by what it measured, and both through the room.
///
/// Red when: the failed attempt is not charged, or the replacement attempt is not metered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failover_attempt_is_metered_like_the_first() {
    let primary = Endpoint::new("p", vec![Reply::Down]);
    let backup = Endpoint::new("q", vec![Reply::Say(observed(777_000, 0))]);
    let rig = rig(
        &[primary.clone(), backup.clone()],
        tokens(100_000_000),
        tokens(100_000_000),
        |config| {
            config.failover.routes.push(FailoverRouteConfig {
                provider: "p".to_owned(),
                model: "m".to_owned(),
                alternatives: vec![ModelTarget::new("q", "m")],
            });
        },
    )
    .await;
    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        (primary.count(), backup.count()),
        (1, 1),
        "one attempt on each (models: {:?} {:?})",
        primary.models.lock(),
        backup.models.lock()
    );
    rig.reported().await;
    let (spent, _) = rig.settled();
    assert!(
        spent >= 777_000 + 8_192,
        "the failed attempt is charged its whole reservation and the replacement what it \
         measured: {spent}"
    );
}

/// A routed child (the `task` tool under a failover policy) whose primary does not open fails
/// over once, inside the child, and both attempts are the session's spend.
///
/// Red when: the child's replacement attempt is not metered through the room, or the failed
/// attempt is not charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_childs_failover_attempt_is_metered_like_the_first() {
    // p serves the parent's request (a task call), then does not open for the child; the
    // child's replacement q answers; p serves the parent's last request.
    let primary = Endpoint::new("p", vec![Reply::Task(observed(4_000, 0)), Reply::Down]);
    let backup = Endpoint::new("q", vec![Reply::Say(observed(300_000, 0))]);
    let rig = rig(
        &[primary.clone(), backup.clone()],
        tokens(100_000_000),
        tokens(100_000_000),
        |config| {
            config.failover.routes.push(FailoverRouteConfig {
                provider: "p".to_owned(),
                model: "m".to_owned(),
                alternatives: vec![ModelTarget::new("q", "m")],
            });
        },
    )
    .await;
    rig.turn(TurnOrigin::Interactive).await;
    assert_eq!(
        (primary.count(), backup.count()),
        (3, 1),
        "parent, the child's failed attempt and the parent again on p; the child's answer on q"
    );
    rig.reported().await;
    let (spent, _) = rig.settled();
    assert!(
        spent >= 4_000 + 300_000 + 4_096,
        "the child's failed attempt is charged its whole reservation (its output ceiling), \
         its replacement what it measured: {spent}"
    );
}

/// The same refusal on a route that has a replacement: the replacement is the same member's
/// request and is refused for the same reason, so the turn ends with a sentence that says what
/// was refused, never silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_on_a_route_with_a_replacement_still_says_so() {
    let primary = Endpoint::new("p", vec![]);
    let backup = Endpoint::new("q", vec![]);
    let rig = rig(
        &[primary.clone(), backup.clone()],
        tokens(1_000_000),
        tokens(10),
        |config| {
            config.failover.routes.push(FailoverRouteConfig {
                provider: "p".to_owned(),
                model: "m".to_owned(),
                alternatives: vec![ModelTarget::new("q", "m")],
            });
        },
    )
    .await;
    let events = rig.turn_events(TurnOrigin::Interactive).await;
    assert_eq!(
        (primary.count(), backup.count()),
        (0, 0),
        "nothing was sent"
    );
    let said = notices(&events);
    assert!(!said.is_empty(), "the turn ended in silence: {events:?}");
    assert!(
        said.iter().any(|line| line.contains("nothing was sent")),
        "{said:?}"
    );
}

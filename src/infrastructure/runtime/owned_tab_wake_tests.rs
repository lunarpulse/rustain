//! Story 27.2, slice 3 (R-272b-12): a wake turn started by `start_staged_for`, for real,
//! through the real `LocalTurnDriver`, the real turn loop and the real tool scheduler, with a
//! scripted provider. Once with the owning tab on screen and once with it behind another tab.
//!
//! What a wake turn must be, and what the tests read it from:
//! * the host's, never the operator's: the tool call's route is `LocalSession` and the tool
//!   set is told its origin is result-driven with the group's lineage;
//! * tainted from its first request: the tool result is published as self-originated;
//! * carrying the children's block in **every** request of the turn, and showing it to the
//!   operator as its own labelled row, which no later request replays as a message;
//! * touching nothing of another tab: focus, draft, queue and view stay as they were.

use super::*;
use crate::adapters::conversation::test_support::{owned_group, owned_member};
use crate::adapters::noop::{
    NoOpApprovalPersistence, NoOpContext, NoOpPersona, NoOpSecurity, NoOpStorage, NoOpUsageLedger,
};
use crate::domain::errors::{ProviderError, ToolError};
use crate::domain::models::provider::ModelDescriptor;
use crate::domain::models::{
    AgentId, Authorship, CapabilityToken, ChatMessage, CompletionOptions, HistorySource, Message,
    MessageRole, ProvenanceTag, StopReason, StreamChunk, ToolDefinition, ToolResult,
};
use crate::domain::ports::{
    BackgroundHost, ContextAssemblerPort, ContextPort, StreamingProvider, ToolSetPort, WorkOrigin,
};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::plan_runtime::PlanRuntime;
use crate::domain::services::tool_scheduler::ToolScheduler;
use futures::stream::BoxStream;
use std::sync::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: a test recorder, never held across an await. Story 27.2.

/// Replies, in order: a read-only tool call, then the final answer.
#[derive(Default)]
struct Script {
    requests: Mutex<Vec<Vec<Message>>>,
}

#[async_trait]
impl StreamingProvider for Script {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        let call = {
            let mut requests = self.requests.lock().expect("script lock");
            requests.push(messages);
            requests.len()
        };
        let chunks = if call == 1 {
            vec![
                StreamChunk::ToolUse {
                    id: "read-1".into(),
                    name: "Read".into(),
                    // The permission chain denies a Read without its path before any tool
                    // runs; the call must be one the host would let through.
                    input: serde_json::json!({"file_path": "notes.txt"}),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ]
        } else {
            vec![
                StreamChunk::Text {
                    content: "done".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "scripted".into()
    }

    fn supports_request_evidence(&self) -> bool {
        true
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        Vec::new()
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
        Ok(crate::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// What the tool set saw of the wake turn's one tool call.
#[derive(Default)]
struct Seen {
    route: Option<crate::domain::models::turn::TurnRoute>,
    origin: Option<WorkOrigin>,
    owner_tab: Option<TabId>,
    published_as: Vec<ProvenanceTag>,
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Seen>,
}

#[async_trait]
impl ToolSetPort for Recorder {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "Read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            parallel_safe: true,
        }]
    }

    async fn execute(
        &self,
        tool_name: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::NotFound(tool_name.into()))
    }

    async fn execute_invocation(
        &self,
        _tool_name: &str,
        tool_use_id: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
        _progress_tx: Option<mpsc::UnboundedSender<crate::domain::events::ToolProgressEvent>>,
        invocation: &crate::domain::models::ToolInvocation<'_>,
    ) -> Result<ToolResult, ToolError> {
        let mut seen = self.seen.lock().expect("recorder lock");
        seen.route = invocation.route;
        if let Some(BackgroundHost::Owned(call)) = invocation.background {
            seen.origin = Some(call.origin.clone());
            seen.owner_tab = Some(call.owner.tab);
        }
        Ok(ToolResult {
            tool_use_id: tool_use_id.into(),
            content: "file contents".into(),
            is_error: false,
            images: Vec::new(),
        })
    }

    async fn publish_result(
        &self,
        _request: &crate::domain::models::ToolCallRequest,
        _invocation: &crate::domain::models::ToolInvocation<'_>,
        provenance: ProvenanceTag,
        _cancel: &CancellationToken,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        self.seen
            .lock()
            .expect("recorder lock")
            .published_as
            .push(provenance);
        result
    }
}

struct World {
    host: OwnedTabHost,
    _handle: Arc<OwnedTabs>,
    _rx: mpsc::Receiver<OwnedTabMessage>,
    driver: LocalTurnDriver,
    script: Arc<Script>,
    tools: Arc<Recorder>,
    tabs: TabManager,
    owner_tab: TabId,
    owner_conversation: String,
    sessions: OwnedSessions,
    lifecycle: TuiTurnLifecycle,
    plans: Arc<PlanRuntime>,
    state: TuiState,
    claim: WakeClaim,
    lineage: LineageSet,
    _workspace: tempfile::TempDir,
}

/// A tab with one group staged for its wake. `focused` is whether that tab is on screen; if
/// not, a second tab is created in front of it and given a draft and a queued message.
fn world(focused: bool) -> World {
    let workspace = tempfile::tempdir().expect("a workspace");
    let (events, _events_rx) = EventBus::new(64);
    std::mem::forget(_events_rx);
    let (host, handle, rx) = OwnedTabHost::new(
        Arc::new(|| Some(ConversationPolicy::disabled())),
        Arc::new(events),
        LocalPrincipal::parse("host").ok(),
    );
    let script = Arc::new(Script::default());
    let tools = Arc::new(Recorder::default());
    let security = Arc::new(NoOpSecurity);
    let tool_port: Arc<dyn ToolSetPort> = tools.clone();
    let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
    let scheduler = ToolScheduler::new(security.clone(), tool_port.clone(), approval, 16);
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    std::mem::forget(event_rx);
    let driver = LocalTurnDriver::new(
        script.clone(),
        Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::domain::models::AppConfig::default(),
        )),
        event_tx,
        security,
        tool_port,
        scheduler,
        Arc::new(crate::adapters::skill_activation::SkillActivator::new()),
        Arc::new(arc_swap::ArcSwap::from_pointee(
            Arc::new(NoOpPersona) as Arc<dyn crate::domain::ports::PersonaPort>
        )),
        Arc::new(arc_swap::ArcSwap::from_pointee(
            Arc::new(NoOpContext) as Arc<dyn ContextPort>
        )),
        Arc::new(arc_swap::ArcSwap::from_pointee(
            None as Option<Arc<dyn ContextAssemblerPort>>,
        )),
        Arc::new(arc_swap::ArcSwap::from_pointee(None)),
        workspace.path().to_path_buf(),
        Arc::new(crate::adapters::filesystem::FileSystemStorage::new(
            workspace.path().join("sessions"),
        )),
        Arc::new(NoOpStorage),
        Arc::new(crate::domain::services::plan_mode_injector::DefaultPlanInjector::new()),
        Arc::new(NoOpUsageLedger),
        crate::infrastructure::telemetry::ActiveRatioWindow::new_in_memory(),
    );

    let mut tabs = TabManager::new(CancellationToken::new());
    let owner_tab = tabs.active_tab_id();
    let owner_conversation = tabs.active_tab().conversation.id.clone();
    let mut sessions = OwnedSessions::new(Some(CapabilityToken::r1_root(AgentId::root())));
    let _ = sessions.scope_for(
        owner_tab,
        &owner_conversation,
        true,
        true,
        &CancellationToken::new(),
    );
    let session = sessions.owner_of_tab(owner_tab).expect("a session").clone();
    if !focused {
        tabs.create_tab();
    }
    let lineage = LineageSet::seed(3);
    let known = lineage.clone();
    let (streaming, queue) = (StreamingState::default(), TurnQueue::default());
    let mut host = host;
    let delivery = {
        let active = ActiveView {
            id: tabs.active_tab_id(),
            conversation: &tabs.active_tab().conversation,
            streaming: &streaming,
            queue: &queue,
        };
        host.compose(
            &session,
            &tabs,
            active,
            Some(session.incarnation),
            (
                Arc::new(move |reference: &str| (reference == "lineage-1").then(|| known.clone())),
                Arc::new(|group: &str| Some(format!("background task for {group}"))),
            ),
        )
        .expect("composed")
    };
    let receiver = Arc::clone(delivery.receiver());
    let local = receiver.local().as_str().to_owned();
    let group = owned_group(
        &receiver,
        &local,
        "g1",
        vec![owned_member(&receiver, &local, "a", 600_000)],
    );
    receiver
        .submit_owned(
            &crate::domain::models::conversation_delivery::SendHandle::authorize(
                delivery.destination.clone(),
            ),
            group,
        )
        .expect("admitted");
    assert!(receiver.schedule(Boundary::Idle, None).staged);
    let (principal, wake_id, incarnation) = receiver.staged_wake_claim().expect("a staged wake");
    World {
        host,
        _handle: handle,
        _rx: rx,
        driver,
        script,
        tools,
        tabs,
        owner_tab,
        owner_conversation,
        sessions,
        lifecycle: TuiTurnLifecycle::default(),
        plans: PlanRuntime::new(),
        state: TuiState::new(80, 24),
        claim: WakeClaim {
            principal,
            wake_id,
            incarnation,
        },
        lineage,
        _workspace: workspace,
    }
}

fn user_rows(requests: &[Vec<Message>]) -> Vec<Vec<String>> {
    requests
        .iter()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message.role == MessageRole::User)
                .map(|message| message.content.clone())
                .collect()
        })
        .collect()
}

/// Start the wake and run its turn to the end. Returns the proxies the loop would hold.
async fn run_wake(world: &mut World) -> (Conversation, StreamingState, SessionManager, TurnQueue) {
    let active_tab = world.tabs.active_tab();
    let mut conversation = active_tab.conversation.clone();
    let mut streaming = StreamingState::default();
    let mut session_manager = active_tab.session.clone();
    let turn_queue = TurnQueue::default();
    let mut pending_save = None;
    let skills = crate::adapters::skill_activation::SkillActivator::new();
    let agents = crate::adapters::agent_activation::AgentActivator::new(Arc::new(NoOpSecurity));
    let root = CancellationToken::new();
    let outcome = world
        .host
        .start_staged_for(
            StartCtx {
                tabs: &mut world.tabs,
                lifecycle: &mut world.lifecycle,
                state: &mut world.state,
                conversation: &mut conversation,
                streaming: &mut streaming,
                session_manager: &mut session_manager,
                turn_queue: &turn_queue,
                pending_save: &mut pending_save,
                driver: &world.driver,
                skills: &skills,
                agents: &agents,
                session_root: &root,
                sessions: &mut world.sessions,
                plans: &world.plans,
            },
            world.owner_tab,
            world.claim.clone(),
        )
        .await;
    assert_eq!(outcome, StartOutcome::Started, "a real turn started");
    let task = world
        .lifecycle
        .take_task(&world.owner_conversation)
        .expect("the producer's task is installed");
    tokio::time::timeout(std::time::Duration::from_secs(20), task)
        .await
        .expect("the wake turn ends")
        .expect("the wake turn does not panic");
    (conversation, streaming, session_manager, turn_queue)
}

fn assert_wake_turn(world: &World, owner_rows: &[ChatMessage]) {
    // The host's turn, not the operator's.
    let seen = world.tools.seen.lock().expect("recorder lock");
    assert_eq!(
        seen.route,
        Some(crate::domain::models::turn::TurnRoute::LocalSession)
    );
    assert_eq!(seen.owner_tab, Some(world.owner_tab));
    // Result-driven, under the lineage of the group it carries.
    match &seen.origin {
        Some(WorkOrigin::Result(Some(carried))) => {
            assert_eq!(carried.remaining(), world.lineage.remaining());
        }
        other => panic!("a wake runs under its group's lineage, got {other:?}"),
    }
    // Tainted: what the turn did is published as self-originated, from its first call.
    assert_eq!(seen.published_as, vec![ProvenanceTag::SelfOriginated]);

    // The children's block rides every request of the turn, on the wake's own row.
    let requests = world.script.requests.lock().expect("script lock");
    assert_eq!(
        requests.len(),
        2,
        "one request for the tool call, one after it"
    );
    for (index, rows) in user_rows(&requests).iter().enumerate() {
        assert!(
            rows.iter().any(|row| row.contains("[conversation delivery")
                && row.contains("result of a")
                && row.starts_with(OWNED_WAKE_NOTICE)),
            "request {index} carries the marked block after the fixed notice: {rows:?}"
        );
    }
    drop(requests);

    // The operator sees the same block as its own labelled row: a system row of peer-display
    // lineage, not the operator's and not the host's, kept in the transcript.
    let result = owner_rows
        .iter()
        .find(|row| row.content.contains("result of a"))
        .expect("the transcript shows what the child wrote");
    assert_eq!(result.role, MessageRole::User);
    assert!(
        result
            .content_blocks
            .contains(&crate::domain::models::ContentBlockType::PeerText),
        "shown as a peer's text: plain, in a gutter, not as markdown"
    );
    assert!(!result.synthetic, "it is not host-synthesized");
    assert_eq!(result.history_source, HistorySource::PeerDisplay);
    assert!(result.content.contains("[conversation delivery"));
    let notice = owner_rows
        .iter()
        .find(|row| row.content == OWNED_WAKE_NOTICE)
        .expect("the wake's own fixed row");
    assert!(notice.synthetic);
    assert_eq!(notice.authorship, Authorship::Unknown);
    // And no later turn re-sends it as a message of its own.
    let history = crate::domain::services::message_builder::build_api_messages(&Conversation {
        messages: owner_rows.to_vec(),
        ..Default::default()
    });
    assert!(
        history
            .iter()
            .all(|message| !message.content.contains("result of a")),
        "the display row is never provider history"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_turn_starts_in_the_focused_tab_as_the_hosts_tainted_result_driven_turn() {
    let mut world = world(true);
    let (conversation, _streaming, _session, _queue) = run_wake(&mut world).await;
    assert_wake_turn(&world, &conversation.messages);
    assert_eq!(world.tabs.active_tab_id(), world.owner_tab);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_turn_starts_in_an_unfocused_tab_and_leaves_the_tab_on_screen_untouched() {
    let mut world = world(false);
    let front = world.tabs.active_tab_id();
    assert_ne!(front, world.owner_tab);
    // The operator's tab in front has a draft, a queued message and an idle stream.
    world.state.input_buffer = "half-written reply".into();
    world.state.cursor_position = 4;
    let queued_before = world.tabs.active_tab().turn_queue.len();
    let front_messages_before = world.tabs.active_tab().conversation.messages.len();

    let (front_conversation, front_streaming, _session, _queue) = run_wake(&mut world).await;

    let owner_rows = world
        .tabs
        .tabs()
        .iter()
        .find(|tab| tab.id == world.owner_tab)
        .expect("the owning tab")
        .conversation
        .messages
        .clone();
    assert_wake_turn(&world, &owner_rows);

    assert_eq!(world.tabs.active_tab_id(), front, "the focus never moved");
    assert_eq!(world.state.input_buffer, "half-written reply");
    assert_eq!(world.state.cursor_position, 4, "the draft is untouched");
    assert_eq!(world.tabs.active_tab().turn_queue.len(), queued_before);
    assert_eq!(
        front_conversation.messages.len(),
        front_messages_before,
        "no row of the wake reached the tab on screen"
    );
    assert!(!front_streaming.is_streaming);
    assert!(!world.lifecycle.is_live(&front_conversation.id));
}

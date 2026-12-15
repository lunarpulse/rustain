//! Row `engage-landing` (AC8): Local Engage end to end, through public APIs only.
//!
//! The front door `SessionHistory::engage_submit` hands one operator instruction over
//! `LocalMessageBus::deliver_operator_instruction` to a real `InProcessSubagentRunner` child.
//! The child runs on a scripted provider that holds every request until the test releases
//! it, so each request boundary is observed structurally (channels and `status_rx`).
#![cfg(feature = "local-engage")]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use rustain::adapters::agent_registry::AgentRegistry;
use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::authority::InProcessAuthorityProvider;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::NoOpApprovalPersistence;
use rustain::adapters::sandbox::NoOpSandbox;
use rustain::adapters::security_adapter::SecurityAdapter;
use rustain::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use rustain::adapters::toolset_adapter::ToolSetAdapter;
use rustain::domain::clock::SystemClock;
use rustain::domain::errors::ProviderError;
use rustain::domain::models::launch_spec::DelegationProfile;
use rustain::domain::models::orchestration_room::LocalEngageReceipt;
use rustain::domain::models::provider::ModelDescriptor;
use rustain::domain::models::provider::ProviderDescriptor;
use rustain::domain::models::{
    AgentId, AgentLaunchSpec, AgentMessage, CapabilityId, CapabilityToken, CompletionOptions,
    CorrelationId, DeliveryOutcome, Envelope, JournalEntry, JournalRecord, Message, ModelTier,
    NodeState, PermissionMode, RoomEvent, SandboxPolicy, StopReason, StreamChunk, TaskHandle,
    ToolPolicy,
};
use rustain::domain::ports::{
    AgentMessageBus, CapabilityProvider, DeliveryError, ProbeOutcome, ProviderInfoPort,
    RelationshipDeliveryPolicy, SandboxManager, SecurityPort, StoragePort, StreamingProvider,
    SubagentRunner, ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::subagent::session_history::{SessionHistory, VisitError, hash_body};
use rustain::infrastructure::subagent::{
    DaemonSingletonLock, ENGAGE_SETTLE_HEADROOM, LocalEngageCommand, LocalEngageStatus,
    LocalEngageTarget, LocalMessageBus, NodeJournal, NodeRecovery, NodeTree, SubagentSpool,
    current_host_binding, current_host_id,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Bound for a wait whose only failure is a hang; it is never a performance bound.
const HANG_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(60);
const INSTRUCTION: &str = "Only report the cause.\nKeep this line private.";
const REPLY: &str = "The cause is fixture evidence.";

type Release = oneshot::Sender<Vec<StreamChunk>>;

/// Hands each provider request to the test; its chunks stream only once released.
struct HeldProvider {
    requests: mpsc::UnboundedSender<(Vec<Message>, Release)>,
}

#[async_trait]
impl StreamingProvider for HeldProvider {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        let (release, held) = oneshot::channel();
        self.requests.send((messages, release)).unwrap();
        let chunks = async move { held.await.unwrap_or_default() };
        // A batch carrying the `[[hold-open]]` marker never ends: the turn stays in flight
        // (until the worker is cancelled) after its chunks were delivered.
        Ok(Box::pin(stream::once(chunks).flat_map(|chunks| {
            let open = chunks.iter().any(|chunk| {
                matches!(chunk, StreamChunk::Text { content, .. } if content.contains("[[hold-open]]"))
            });
            let tail: BoxStream<'static, StreamChunk> = if open {
                Box::pin(stream::pending())
            } else {
                Box::pin(stream::empty())
            };
            stream::iter(chunks).chain(tail)
        })))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "held-engage-conformance".into()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
        Ok(ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// The production bus, counting every operator handoff it is asked to make.
struct CountingBus {
    inner: LocalMessageBus,
    handoffs: AtomicUsize,
}

impl CountingBus {
    fn handoffs(&self) -> usize {
        self.handoffs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentMessageBus for CountingBus {
    async fn deliver(
        &self,
        to: &AgentId,
        env: Envelope<AgentMessage>,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.inner.deliver(to, env).await
    }

    async fn deliver_operator_instruction(
        &self,
        to: &AgentId,
        env: Envelope<AgentMessage>,
        writer: &CancellationToken,
        custody: &(dyn for<'a> Fn(&'a mut (dyn FnMut() + 'a)) -> bool + Send + Sync),
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.handoffs.fetch_add(1, Ordering::SeqCst);
        self.inner
            .deliver_operator_instruction(to, env, writer, custody)
            .await
    }
}

/// A production runner rooted at `workspace`, wired as the in-crate runner rig is.
async fn production_runner(
    workspace: &Path,
    provider: Arc<dyn StreamingProvider>,
    registry: Arc<NodeTree>,
) -> InProcessSubagentRunner {
    let path = workspace.to_path_buf();
    let storage = Arc::new(FileSystemStorage::new(path.clone())) as Arc<dyn StoragePort>;
    let security = Arc::new(SecurityAdapter::new(path.clone())) as Arc<dyn SecurityPort>;
    security.set_mode(PermissionMode::Yolo);
    let sandbox = Arc::new(ArcSwap::from_pointee(
        Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>
    ));
    let parent_policy = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::Permissive));
    let (event_bus, _events) = EventBus::new(1024);
    let event_bus = Arc::new(event_bus);
    let mut tools = ToolSetAdapter::new(path, storage.clone(), sandbox, parent_policy.clone());
    tools.set_event_tx(event_bus.domain_tx.clone());
    let tools = Arc::new(tools) as Arc<dyn ToolSetPort>;
    let approval = ApprovalRuntime::new(1024, Arc::new(NoOpApprovalPersistence));
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval.clone(), 1024);
    let spool = Arc::new(SubagentSpool::new(workspace.join("spool")).await.unwrap());
    let root_authority = CapabilityToken::r1_root(AgentId::root());
    let ledger = Arc::new(AuthorityLedger::new(
        root_authority.clone(),
        Arc::new(SystemClock::default()),
    ));
    let authority = Arc::new(InProcessAuthorityProvider::new(ledger));
    InProcessSubagentRunner::new(
        provider,
        storage,
        security,
        tools,
        approval,
        scheduler,
        event_bus,
        registry,
        parent_policy,
        spool,
        authority,
        root_authority,
    )
}

fn launch_spec() -> AgentLaunchSpec {
    AgentLaunchSpec {
        prompt: "Investigate the diagnostic file.".into(),
        effective_model: "test-model".into(),
        tier: ModelTier::CheapAgentic,
        tools_allow: ToolPolicy::InheritFromParent,
        parent_ctx_tokens: 0,
        sandbox_override: None,
        parent_trace: None,
        isolated: false,
        delegation: DelegationProfile::Child,
        inherited_skill_restriction: None,
        model_route: None,
        agent_definition: None,
        effort: None,
    }
}

/// One completed tool batch: the request boundary an accepted instruction waits for.
fn tool_batch() -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            id: "diagnostic-read".into(),
            name: "Read".into(),
            input: serde_json::json!({ "file_path": "diagnostic.txt" }),
        },
        StreamChunk::TurnComplete {
            stop_reason: StopReason::ToolUse,
            explicit_terminal: true,
        },
    ]
}

/// The worker's exact final answer.
fn final_reply() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Text {
            content: REPLY.into(),
            parent_tool_use_id: None,
        },
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
    ]
}

/// One owned local worker running on the held provider, with its custody and bus.
struct Rig {
    workspace: tempfile::TempDir,
    journal: Arc<NodeJournal>,
    registry: Arc<NodeTree>,
    history: Arc<SessionHistory>,
    bus: CountingBus,
    writer: CancellationToken,
    target: LocalEngageTarget,
    requests: mpsc::UnboundedReceiver<(Vec<Message>, Release)>,
    /// Every provider request, in order.
    seen: Vec<Vec<Message>>,
    handle: TaskHandle,
    _runner: InProcessSubagentRunner,
}

impl Rig {
    /// Launches the worker and holds its first request, returning that request's release.
    async fn start() -> (Self, Release) {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        tokio::fs::write(root.join("diagnostic.txt"), "fixture evidence")
            .await
            .unwrap();
        let journal = Arc::new(NodeJournal::open_workspace(root).await.unwrap());
        let host = current_host_binding(root);
        let tree = NodeTree::new()
            .with_journal(journal.clone())
            .with_host_binding(host.clone());
        let registry = Arc::new(tree);
        let artifacts = Arc::new(FileSystemArtifactStore::new(root));
        let history = Arc::new(SessionHistory::new(journal.clone(), artifacts, host));
        let policy = Arc::new(RelationshipDeliveryPolicy);
        let bus = CountingBus {
            inner: LocalMessageBus::new((*registry).clone(), policy),
            handoffs: AtomicUsize::new(0),
        };
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let provider = Arc::new(HeldProvider {
            requests: requests_tx,
        });
        let runner = production_runner(root, provider, registry.clone())
            .await
            .with_local_engage_history(history.clone());
        let target = LocalEngageTarget {
            root: "engage-conformance-root".into(),
            attempt: AgentId::new(),
        };
        history.begin(&target.root, &target.attempt).unwrap();
        let cancel = CancellationToken::new();
        let handle = runner
            .launch(launch_spec(), cancel, None, target.attempt.clone())
            .await
            .unwrap();
        let mut rig = Self {
            workspace,
            journal,
            registry,
            history,
            bus,
            writer: CancellationToken::new(),
            target,
            requests,
            seen: Vec::new(),
            handle,
            _runner: runner,
        };
        let first = rig.next_request().await;
        assert_eq!(rig.seen[0].len(), 1, "the prompt alone");
        let mut state = rig.registry.status_rx(&rig.target.attempt).await.unwrap();
        state.wait_for(|s| *s == NodeState::Running).await.unwrap();
        (rig, first)
    }

    async fn next_request(&mut self) -> Release {
        let (messages, release) = self.requests.recv().await.expect("a held request");
        self.seen.push(messages);
        release
    }

    fn command(&self, correlation: &str) -> LocalEngageCommand {
        LocalEngageCommand {
            target: self.target.clone(),
            correlation: CorrelationId::new(correlation),
            text: INSTRUCTION.into(),
        }
    }

    /// Submits `command` through the front door while the first request is held, then
    /// completes one tool batch, so the instruction rides the next held request.
    async fn attach(&mut self, command: &LocalEngageCommand, first: Release) -> Release {
        let submitted = self
            .history
            .engage_submit(command.clone(), &self.registry, &self.bus, &self.writer)
            .await;
        assert_eq!(submitted.unwrap(), LocalEngageStatus::Accepted);
        assert_eq!(self.bus.handoffs(), 1);
        first.send(tool_batch()).unwrap();
        let next = self.next_request().await;
        let instruction = self.seen[1].last().unwrap();
        assert_eq!(
            instruction.content,
            format!("Local operator instruction:\n{INSTRUCTION}")
        );
        next
    }

    /// Waits for the worker's terminal status stream to end, then for the registry's status
    /// bridge (a detached task) to publish the terminal state, which it does only after the
    /// terminal journal checkpoint: a read that captures the journal revision must not race
    /// that last append.
    async fn finish(&mut self) {
        let mut registry_state = self.registry.status_rx(&self.target.attempt).await;
        let mut completed = false;
        while let Some(status) = self.handle.status_rx.recv().await {
            completed |= status == NodeState::Completed;
        }
        assert!(completed, "the worker completes after its reply");
        assert!(self.requests.try_recv().is_err(), "no request after exit");
        if let Some(state) = registry_state.as_mut() {
            // Bounded: a journal too full for the checkpoint never publishes; the caller's
            // own assertions then judge the outcome.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                state.wait_for(|state| state.is_terminal()),
            )
            .await;
        }
    }

    /// Provider requests whose messages carry the instruction text.
    fn instruction_requests(&self) -> usize {
        self.seen
            .iter()
            .filter(|request| {
                request
                    .iter()
                    .any(|message| message.content.contains(INSTRUCTION))
            })
            .count()
    }

    /// A process restart: a fresh ledger over the same journal and artifacts.
    fn restarted_history(&self) -> SessionHistory {
        let root = self.workspace.path();
        SessionHistory::new(
            self.journal.clone(),
            Arc::new(FileSystemArtifactStore::new(root)),
            current_host_binding(root),
        )
    }

    /// Every room journal file under the workspace, as raw text.
    fn raw_journal(&self) -> String {
        let rooms = self.workspace.path().join(".rustain").join("rooms");
        let mut journal = String::new();
        for entry in std::fs::read_dir(rooms).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                journal.push_str(&std::fs::read_to_string(path).unwrap());
                journal.push('\n');
            }
        }
        journal
    }

    /// The `local_engagement` rows for `correlation`, in journal order, read as plain JSON
    /// lines the way the native proof's `journal_receipt` reads them.
    fn engagement_rows(&self, correlation: &CorrelationId) -> Vec<serde_json::Value> {
        let correlation = serde_json::to_value(correlation).unwrap();
        let attempt = serde_json::to_value(&self.target.attempt).unwrap();
        self.raw_journal()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .map(|entry| entry["record"].clone())
            // A reply settles in one atomic `batch` line with its obligation discharge.
            .flat_map(|record| match record["kind"].as_str() {
                Some("batch") => record["payload"].as_array().cloned().unwrap_or_default(),
                _ => vec![record],
            })
            .filter(|record| record["kind"] == "room")
            .map(|record| record["payload"].clone())
            .filter(|event| {
                event["event"] == "local_engagement"
                    && event["correlation"] == correlation
                    && event["attempt"] == attempt
                    && event["root"] == self.target.root.as_str()
            })
            .collect()
    }

    /// The instruction body never reaches the journal, not even as an escaped fragment.
    fn assert_journal_holds_no_instruction(&self) {
        let journal = self.raw_journal();
        for fragment in INSTRUCTION.lines() {
            assert!(
                !journal.contains(fragment),
                "the journal holds {fragment:?}"
            );
        }
    }
}

#[tokio::test]
async fn submitted_instruction_rides_one_request_and_settles_replied_with_the_exact_reply() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("conformance-replied");
        let second = rig.attach(&command, first).await;
        let attached = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        let Some(LocalEngageStatus::Attached { request }) = attached else {
            panic!("expected the instruction attached to the held request");
        };

        second.send(final_reply()).unwrap();
        rig.finish().await;

        let replied = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        let Some(LocalEngageStatus::Replied {
            request: replied_request,
            ordinal,
            artifact,
        }) = replied
        else {
            panic!("expected the exact committed reply");
        };
        assert_eq!(replied_request, request);
        assert_eq!(
            ordinal, 2,
            "the reply is the worker's second committed turn"
        );
        let detail = rig
            .history
            .engage_reply_detail(&rig.target, &command.correlation)
            .await
            .unwrap()
            .expect("a replied receipt has a readable reply");
        assert_eq!(detail.text, REPLY);

        let rows = rig.engagement_rows(&command.correlation);
        let states: Vec<_> = rows
            .iter()
            .map(|row| row["receipt"]["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["recorded", "attached", "replied"]);
        let digest = serde_json::to_value(hash_body(INSTRUCTION)).unwrap();
        assert!(rows.iter().all(|row| row["digest"] == digest));
        assert_eq!(rows[1]["receipt"]["request"], request.as_str());
        assert_eq!(rows[2]["receipt"]["request"], request.as_str());
        assert_eq!(rows[2]["receipt"]["ordinal"], 2);
        let cited = serde_json::to_value(&artifact).unwrap();
        assert_eq!(rows[2]["receipt"]["artifact"], cited);

        assert_eq!(rig.bus.handoffs(), 1);
        assert_eq!(rig.instruction_requests(), 1);
        rig.assert_journal_holds_no_instruction();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restarted_history_answers_unknown_from_the_journal_and_never_hands_off_again() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("conformance-restart");
        let second = rig.attach(&command, first).await;

        // Restart while the instruction rides the held request: the new ledger knows only
        // the journal, so the attached prefix is Unknown and the duplicate is not resent.
        let restarted = rig.restarted_history();
        let status = restarted
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        assert_eq!(status, Some(LocalEngageStatus::Unknown));
        let resubmitted = restarted
            .engage_submit(command.clone(), &rig.registry, &rig.bus, &rig.writer)
            .await
            .unwrap();
        assert_eq!(resubmitted, LocalEngageStatus::Unknown);
        assert_eq!(rig.bus.handoffs(), 1, "no second handoff");

        second.send(final_reply()).unwrap();
        rig.finish().await;

        assert_eq!(rig.bus.handoffs(), 1);
        assert_eq!(rig.instruction_requests(), 1);
        let rows = rig.engagement_rows(&command.correlation);
        let states: Vec<_> = rows
            .iter()
            .map(|row| row["receipt"]["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["recorded", "attached", "replied"]);
        rig.assert_journal_holds_no_instruction();
    })
    .await
    .unwrap();
}

/// An empty provider catalogue: the reader never resolves a model.
struct NoProviders;

impl ProviderInfoPort for NoProviders {
    fn active_delegate_id(&self) -> String {
        String::new()
    }
    fn get_model(&self, _: &str, _: &str) -> Option<ModelDescriptor> {
        None
    }
    fn get_model_provider(&self, _: &str, _: Option<&str>) -> Option<String> {
        None
    }
    fn list_providers(&self) -> Vec<ProviderDescriptor> {
        Vec::new()
    }
    fn list_models_by_provider(&self, _: &str) -> Vec<ModelDescriptor> {
        Vec::new()
    }
    fn get_provider(&self, _: &str) -> Option<Arc<dyn StreamingProvider>> {
        None
    }
    fn set_active_provider(&self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    fn now_unix(&self) -> i64 {
        0
    }
    fn today_start_unix_ms(&self) -> i64 {
        0
    }
}

/// The parent-facing `read_task_output` reader over the rig's workspace spool.
async fn spool_reader(rig: &Rig) -> SubagentProvider {
    let root = rig.workspace.path();
    let spool = Arc::new(SubagentSpool::new(root.join("spool")).await.unwrap());
    let provider = SubagentProvider::new(
        Arc::new(rig._runner.clone()),
        rig.registry.clone(),
        Arc::new(tokio::sync::RwLock::new(AgentRegistry::new())),
        Arc::new(NoProviders),
        spool,
    );
    let root_authority = CapabilityToken::r1_root(AgentId::root());
    let ledger = Arc::new(AuthorityLedger::new(
        root_authority.clone(),
        Arc::new(SystemClock::default()),
    ));
    let authority = Arc::new(InProcessAuthorityProvider::new(ledger));
    provider.set_authority(authority, root_authority).await;
    provider
}

fn read_task_output() -> CapabilityId {
    CapabilityId {
        protocol: "subagent".into(),
        server: String::new(),
        tool: "read_task_output".into(),
    }
}

/// A worker that answers an addressed request after reasoning about the instruction: the
/// parent-facing reader returns the public reply and never the reasoning or the
/// instruction, and the reasoning is persisted nowhere (no sidecar spool, no other file).
#[tokio::test]
async fn addressed_worker_reasoning_never_reaches_the_parent_through_read_task_output() {
    const REASONING: &str = "PRIVATE_REASONING_SENTINEL";
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("conformance-reasoning");
        let second = rig.attach(&command, first).await;
        let mut chunks = vec![StreamChunk::Thinking {
            content: format!("{REASONING} {INSTRUCTION}"),
            parent_tool_use_id: None,
        }];
        chunks.extend(final_reply());
        second.send(chunks).unwrap();
        rig.finish().await;

        let reader = spool_reader(&rig).await;
        let task = rig.handle.task_id.clone();
        for input in [
            serde_json::json!({ "task_id": task }),
            serde_json::json!({ "task_id": task, "range": "0-4095" }),
        ] {
            let result = reader
                .invoke(&read_task_output(), input, CancellationToken::new())
                .await
                .unwrap();
            assert!(!result.is_error);
            assert!(result.content.contains(REPLY));
            assert!(!result.content.contains(REASONING));
            for fragment in INSTRUCTION.lines() {
                assert!(
                    !result.content.contains(fragment),
                    "the reader returned {fragment:?}"
                );
            }
        }

        // No diagnostic sidecar: exactly one spool output exists, and the reasoning marker
        // is in no file of the workspace.
        let mut outputs = 0;
        for entry in std::fs::read_dir(rig.workspace.path().join("spool")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "out") {
                outputs += 1;
            }
        }
        assert_eq!(outputs, 1, "no diagnostic spool file may be written");
        let mut pending = vec![rig.workspace.path().to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    let text = String::from_utf8_lossy(&bytes);
                    assert!(
                        !text.contains(REASONING),
                        "reasoning persisted in {}",
                        path.display()
                    );
                }
            }
        }
    })
    .await
    .unwrap();
}

/// The Visit journal scan budget (`MAX_VISIT_JOURNAL_BYTES`), a private constant of the journal.
const JOURNAL_BUDGET: usize = 64 * 1024 * 1024;
/// The largest journal length after the `Recorded` receipt that `engage_submit` admits;
/// the headroom left under the budget settles the rest of the flow.
const RECORDED_BOUND: usize = JOURNAL_BUDGET - ENGAGE_SETTLE_HEADROOM;
/// A 13-digit stamp, as every real append writes.
const STAMP_MS: i64 = 1_700_000_000_000;
/// The size of one padding row; the last row may reach twice this.
const PAD_ROW: usize = 16 * 1024 * 1024;

/// Length of the journal line `JournalEntry::new(seq, record, ..)` encodes to.
fn encoded_len(seq: u64, record: JournalRecord) -> usize {
    serde_json::to_vec(&JournalEntry::new(seq, record, STAMP_MS))
        .unwrap()
        .len()
        + 1
}

impl Rig {
    fn journal_len(&self) -> usize {
        std::fs::metadata(self.journal.path()).unwrap().len() as usize
    }

    fn recorded_row(&self, correlation: &str) -> JournalRecord {
        JournalRecord::Room(RoomEvent::LocalEngagement {
            root: self.target.root.clone(),
            attempt: self.target.attempt.clone(),
            correlation: CorrelationId::new(correlation),
            digest: hash_body(INSTRUCTION),
            receipt: LocalEngageReceipt::Recorded,
        })
    }

    /// Appends real, valid `Successor` rows (a few large aliases, each one line) through
    /// the public `NodeJournal::append`, so that the `Recorded` receipt `engage_submit`
    /// writes next leaves the journal exactly `recorded_end` bytes long. Called once the
    /// worker is live and held, so the live node's own rows are already in the journal.
    async fn pad_before_recorded(&self, correlation: &str, recorded_end: usize) {
        let mut seq = self
            .journal
            .load()
            .await
            .unwrap()
            .last()
            .map_or(1, |row| row.seq + 1);
        let (predecessor, successor) = (AgentId::new(), AgentId::new());
        let pad = |alias: String| JournalRecord::Successor {
            predecessor: predecessor.clone(),
            successor: successor.clone(),
            alias,
        };
        loop {
            let receipt = encoded_len(seq + 1, self.recorded_row(correlation));
            let bare = encoded_len(seq, pad(String::new()));
            let needed = recorded_end - receipt - self.journal_len() - bare;
            let last = needed <= 2 * PAD_ROW;
            let alias = if last { needed } else { PAD_ROW };
            self.journal.append(pad("a".repeat(alias))).await.unwrap();
            if last {
                break;
            }
            seq += 1;
        }
    }
}

fn count_rows(rows: &[JournalEntry], wanted: impl Fn(&JournalRecord) -> bool) -> usize {
    rows.iter().filter(|row| wanted(&row.record)).count()
}

/// A live node whose journal is just under the `Recorded` admission bound: the whole flow
/// (taint checkpoint, Attached, turn rows, Replied, discharge) completes with the exact
/// reply, the journal stays valid and within the budget, and no obligation is violated.
#[tokio::test]
async fn near_cap_journal_just_under_the_bound_settles_the_whole_flow_exactly() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("near-cap-replied");
        rig.pad_before_recorded("near-cap-replied", RECORDED_BOUND)
            .await;
        let second = rig.attach(&command, first).await;
        let attached = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        let Some(LocalEngageStatus::Attached { request }) = attached else {
            panic!("expected the instruction attached to the held request");
        };

        second.send(final_reply()).unwrap();
        rig.finish().await;

        let replied = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        let Some(LocalEngageStatus::Replied {
            request: replied_request,
            ordinal,
            ..
        }) = replied
        else {
            panic!("expected the exact committed reply");
        };
        assert_eq!(replied_request, request);
        assert_eq!(ordinal, 2);
        let detail = rig
            .history
            .engage_reply_detail(&rig.target, &command.correlation)
            .await
            .unwrap()
            .expect("a replied receipt has a readable reply");
        assert_eq!(detail.text, REPLY);

        let states: Vec<_> = rig
            .engagement_rows(&command.correlation)
            .iter()
            .map(|row| row["receipt"]["state"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(states, ["recorded", "attached", "replied"]);
        let rows = rig.journal.load().await.expect("every journal row parses");
        let discharged = count_rows(&rows, |record| {
            matches!(record, JournalRecord::ObligationDischarged { .. })
        });
        let violated = count_rows(&rows, |record| {
            matches!(record, JournalRecord::ObligationViolation { .. })
        });
        assert_eq!(discharged, 1);
        assert_eq!(violated, 0);
        assert!(rig.journal_len() <= JOURNAL_BUDGET);
        rig.assert_journal_holds_no_instruction();
    })
    .await
    .unwrap();
}

/// One byte over the `Recorded` admission bound the submit is refused: nothing is handed
/// off, no obligation row is written, the worker is unaffected and still completes, and
/// the journal stays valid and within the budget.
#[tokio::test]
async fn near_cap_journal_just_over_the_bound_refuses_without_touching_the_worker() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("near-cap-over");
        rig.pad_before_recorded("near-cap-over", RECORDED_BOUND + 1)
            .await;
        let submitted = rig
            .history
            .engage_submit(command, &rig.registry, &rig.bus, &rig.writer)
            .await;
        assert!(
            matches!(submitted, Err(VisitError::Storage(_))),
            "the Recorded row is refused by the bounded append: {submitted:?}"
        );
        assert_eq!(rig.bus.handoffs(), 0, "no handoff");
        let state = rig.registry.status_rx(&rig.target.attempt).await.unwrap();
        assert_eq!(*state.borrow(), NodeState::Running);

        first.send(final_reply()).unwrap();
        rig.finish().await;
        let rows = rig.journal.load().await.expect("every journal row parses");
        let obligations = count_rows(&rows, |record| {
            matches!(
                record,
                JournalRecord::ObligationAccepted { .. }
                    | JournalRecord::ObligationDischarged { .. }
                    | JournalRecord::ObligationViolation { .. }
            )
        });
        assert_eq!(obligations, 0, "no obligation row is left pending");
        assert!(rig.journal_len() <= JOURNAL_BUDGET);
        rig.assert_journal_holds_no_instruction();
    })
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------------------
// Restart interleavings: the process stops after ANY journal line of a real session, with or
// without a storage fault earlier in it, and restarts on what is durable.
// ---------------------------------------------------------------------------------------

/// What the durable rows of one session prove about the instruction and its obligation.
struct Prefix {
    accepted: bool,
    settled_obligation: bool,
    states: Vec<String>,
}

impl Prefix {
    fn read(bytes: &[u8], target: &LocalEngageTarget, correlation: &CorrelationId) -> Self {
        let correlation = serde_json::to_value(correlation).unwrap();
        let attempt = serde_json::to_value(&target.attempt).unwrap();
        let mut records = Vec::new();
        for line in bytes.split(|byte| *byte == b'\n') {
            // A torn final line is not part of what is durable.
            let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            match entry["record"]["kind"].as_str() {
                Some("batch") => records.extend(
                    entry["record"]["payload"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                ),
                _ => records.push(entry["record"].clone()),
            }
        }
        let mut prefix = Self {
            accepted: false,
            settled_obligation: false,
            states: Vec::new(),
        };
        for record in records {
            let payload = &record["payload"];
            match record["kind"].as_str() {
                Some("obligation_accepted")
                    if payload["correlation_id"] == correlation && payload["node"] == attempt =>
                {
                    prefix.accepted = true;
                }
                Some("obligation_discharged" | "obligation_violation")
                    if payload["correlation_id"] == correlation && payload["node"] == attempt =>
                {
                    prefix.settled_obligation = true;
                }
                // The uncertainty notice settles an operator obligation like a violation does.
                Some("room")
                    if payload["event"] == "obligation_uncertain"
                        && payload["correlation_id"] == correlation
                        && payload["node"] == attempt =>
                {
                    prefix.settled_obligation = true;
                }
                Some("room")
                    if payload["event"] == "local_engagement"
                        && payload["correlation"] == correlation
                        && payload["attempt"] == attempt =>
                {
                    prefix
                        .states
                        .push(payload["receipt"]["state"].as_str().unwrap().to_owned());
                }
                _ => {}
            }
        }
        prefix
    }

    fn has(&self, state: &str) -> bool {
        self.states.iter().any(|seen| seen == state)
    }

    /// Recovery restores the obligation as pending unless it is already settled in the
    /// journal or the receipt chain proves the instruction never reached the worker
    /// (`recovery_proves_settled`) or was fulfilled.
    fn expects_pending_obligation(&self) -> bool {
        self.accepted && !self.settled_obligation && self.has("attached") && !self.has("replied")
    }
}

impl Rig {
    /// Restarts the process after every journal line (and with every next line torn) of the
    /// finished session, in place over the same workspace, and checks what the new process
    /// may claim: the receipt is never live and never replayed, a committed reply stays
    /// exact, an obligation is never silently dropped or settled twice, the startup pass is
    /// idempotent, and no instruction text reaches the journal.
    async fn assert_every_restart_point_is_honest(
        &self,
        command: &LocalEngageCommand,
    ) -> std::collections::BTreeSet<&'static str> {
        let mut seen = std::collections::BTreeSet::new();
        let mut pending_seen = false;
        let path = self.journal.path().to_path_buf();
        let full = std::fs::read(&path).expect("journal bytes");
        let lines: Vec<&[u8]> = full.split_inclusive(|byte| *byte == b'\n').collect();
        let root = self.workspace.path();
        for keep in 0..=lines.len() {
            let torn = (keep < lines.len()).then(|| &lines[keep][..lines[keep].len() / 2]);
            for fragment in [None, torn] {
                let mut bytes: Vec<u8> = lines[..keep].concat();
                if let Some(fragment) = fragment {
                    bytes.extend_from_slice(fragment);
                }
                let label = format!("after {keep} lines (torn next: {})", fragment.is_some());
                std::fs::write(&path, &bytes).expect("rewrite journal prefix");
                let prefix = Prefix::read(&bytes, &self.target, &command.correlation);

                let journal = Arc::new(NodeJournal::open_workspace(root).await.unwrap());
                let host = current_host_binding(root);
                let tree = Arc::new(
                    NodeTree::new()
                        .with_journal(journal.clone())
                        .with_host_binding(host.clone()),
                );
                for pass in 1..=2 {
                    let singleton = DaemonSingletonLock::try_acquire(root).await.unwrap();
                    NodeRecovery::reconcile(&journal, &tree, &singleton, &current_host_id(root))
                        .await
                        .unwrap_or_else(|error| panic!("{label}: recovery pass {pass}: {error}"));
                }
                let history = SessionHistory::new(
                    journal.clone(),
                    Arc::new(FileSystemArtifactStore::new(root)),
                    host,
                );

                // The receipt: never live, never replayed.
                let status = match history
                    .engage_status(&self.target, &command.correlation)
                    .await
                {
                    Ok(status) => status,
                    // A torn tail fails the Visit projection closed until the next ordinary
                    // append repairs it (the receipt then reads as Unknown to the operator);
                    // the receipt itself is never claimed live.
                    Err(VisitError::Storage(message))
                        if fragment.is_some()
                            && message.contains("incomplete Visit journal revision") =>
                    {
                        journal
                            .append(JournalRecord::AliasBound {
                                node: self.target.attempt.clone(),
                                alias: "torn-tail-repair".into(),
                            })
                            .await
                            .unwrap();
                        history
                            .engage_status(&self.target, &command.correlation)
                            .await
                            .unwrap()
                    }
                    Err(error) => panic!("{label}: {error:?}"),
                };
                seen.insert(match &status {
                    None => "none",
                    Some(LocalEngageStatus::Unknown) => "unknown",
                    Some(LocalEngageStatus::Replied { .. }) => "replied",
                    Some(LocalEngageStatus::Refused { .. }) => "refused",
                    Some(_) => "live",
                });
                match (&status, prefix.has("recorded")) {
                    (None, false) => {}
                    (Some(LocalEngageStatus::Replied { .. }), true) => {
                        assert!(prefix.has("replied"), "{label}: Replied without its row");
                        let detail = history
                            .engage_reply_detail(&self.target, &command.correlation)
                            .await
                            .unwrap()
                            .unwrap_or_else(|| panic!("{label}: a Replied receipt reads"));
                        assert_eq!(detail.text, REPLY, "{label}: the exact committed reply");
                    }
                    (
                        Some(LocalEngageStatus::Unknown | LocalEngageStatus::Refused { .. }),
                        true,
                    ) => {
                        assert!(!prefix.has("replied"), "{label}: a committed reply is lost");
                    }
                    other => panic!("{label}: a restarted receipt may not be {other:?}"),
                }
                if status.is_some() {
                    let bus = CountingBus {
                        inner: LocalMessageBus::new(
                            (*tree).clone(),
                            Arc::new(RelationshipDeliveryPolicy),
                        ),
                        handoffs: AtomicUsize::new(0),
                    };
                    let again = history
                        .engage_submit(command.clone(), &tree, &bus, &self.writer)
                        .await
                        .unwrap();
                    assert_eq!(Some(again), status, "{label}: a known correlation answers");
                    assert_eq!(bus.handoffs(), 0, "{label}: no second handoff");
                }

                // The obligation: pending exactly when nothing settled it.
                let before = journal.load().await.expect("rows").len();
                let violated = tree
                    .journal_obligation_violations(&self.target.attempt)
                    .await
                    .unwrap();
                assert!(
                    !violated.contains(&command.correlation),
                    "{label}: an operator instruction is never a violation"
                );
                let rows = journal.load().await.expect("rows");
                let pending =
                    obligation_rows(&rows[before..], &self.target.attempt, &command.correlation)
                        .uncertain
                        == 1;
                pending_seen |= pending;
                assert_eq!(
                    pending,
                    prefix.expects_pending_obligation(),
                    "{label}: pending obligation (rows {:?}, accepted {})",
                    prefix.states,
                    prefix.accepted
                );
                let rows = journal.load().await.expect("every row parses");
                let settlements = count_rows(&rows, |record| {
                    matches!(
                        record,
                        JournalRecord::ObligationDischarged { .. }
                            | JournalRecord::ObligationViolation { .. }
                    )
                });
                assert!(settlements <= 1, "{label}: one settlement at most");
            }
        }
        // Leave the full journal behind for the caller's own assertions.
        std::fs::write(&path, &full).expect("restore the journal");
        assert!(
            pending_seen,
            "some restart point must exercise a restored pending obligation"
        );
        seen
    }

    /// The worker's status stream has ended (any terminal outcome).
    async fn worker_ended(&mut self) {
        while self.handle.status_rx.recv().await.is_some() {}
    }
}

#[tokio::test]
async fn a_restart_after_any_line_of_a_replied_session_is_honest() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("crash-replied");
        let second = rig.attach(&command, first).await;
        second.send(final_reply()).unwrap();
        rig.finish().await;
        let seen = rig.assert_every_restart_point_is_honest(&command).await;
        assert_eq!(
            seen,
            ["none", "replied", "unknown"].into_iter().collect(),
            "the replay covers an unrecorded, an unknown and a replied receipt"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_restart_after_any_line_of_a_killed_attached_session_is_honest() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("crash-killed");
        let _held = rig.attach(&command, first).await;
        rig.registry
            .cascade_kill(&rig.target.attempt, std::time::Duration::from_secs(5))
            .await
            .expect("the kill is confirmed");
        rig.worker_ended().await;
        let status = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        assert_ne!(
            status
                .as_ref()
                .map(|status| matches!(status, LocalEngageStatus::Replied { .. })),
            Some(true),
            "a killed worker never replies"
        );
        let seen = rig.assert_every_restart_point_is_honest(&command).await;
        assert!(
            seen.contains("unknown") && !seen.contains("replied"),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_storage_fault_mid_session_then_a_restart_never_claims_a_reply_or_loses_the_obligation() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("crash-fault");
        let second = rig.attach(&command, first).await;
        // The journal's lock file becomes a directory: every later append is refused
        // before a byte is written.
        let lock = rig.journal.path().with_extension("lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir(&lock).expect("break the lock path");
        second.send(final_reply()).unwrap();
        rig.worker_ended().await;
        let status = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        assert!(
            !matches!(status, Some(LocalEngageStatus::Replied { .. })),
            "a reply that could not be committed is never claimed: {status:?}"
        );
        std::fs::remove_dir(&lock).expect("heal the lock path");
        let seen = rig.assert_every_restart_point_is_honest(&command).await;
        assert!(
            seen.contains("unknown") && !seen.contains("replied"),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

/// Every regular file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// R14-H2: a provider that QUOTES the private instruction in ordinary text (split across
/// chunks) never reaches a public sink: the spool, the Visit artifacts and the journal hold
/// nothing of it, the receipt is not `Replied`, and an unrelated reply still settles exactly.
#[tokio::test]
async fn a_reply_that_quotes_the_private_instruction_reaches_no_public_sink() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("quoted-reply");
        let second = rig.attach(&command, first).await;
        second
            .send(vec![
                StreamChunk::Text {
                    content: "As instructed: only report".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::Text {
                    content: " the cause. Keep this".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::Text {
                    content: " line private.".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ])
            .unwrap();
        rig.finish().await;
        let status = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        assert!(
            !matches!(status, Some(LocalEngageStatus::Replied { .. })),
            "an echoing reply is never an exact receipt: {status:?}"
        );
        for path in files_under(rig.workspace.path()) {
            if path
                .file_name()
                .is_some_and(|name| name == "diagnostic.txt")
            {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes).to_lowercase();
            for fragment in [
                "only report the cause",
                "keep this line private",
                "report the cause",
            ] {
                assert!(
                    !text.contains(fragment),
                    "{} holds the private instruction",
                    path.display()
                );
            }
        }
    })
    .await
    .unwrap();
}

/// R14-H-b: a Kill during an addressed turn whose buffered, unclassified text quotes the
/// instruction publishes none of it: not to the structured yield (result store / salvage), not to
/// the spool, the Visit artifacts or the journal.
#[tokio::test]
async fn a_kill_during_an_addressed_turn_publishes_no_buffered_text() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("quoted-then-killed");
        let second = rig.attach(&command, first).await;
        second
            .send(vec![StreamChunk::Text {
                content:
                    "[[hold-open]] As instructed: only report the cause. Keep this line private."
                        .into(),
                parent_tool_use_id: None,
            }])
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        rig.registry
            .cascade_kill(&rig.target.attempt, std::time::Duration::from_secs(5))
            .await
            .expect("the kill is confirmed");
        rig.worker_ended().await;
        let mut yielded = Vec::new();
        if let Some(rx) = rig.handle.yield_rx.as_mut() {
            while let Ok(item) = rx.try_recv() {
                yielded.push(item);
            }
        }
        for item in &yielded {
            assert!(
                !item.to_lowercase().contains("report the cause"),
                "the structured yield carries private text: {item}"
            );
        }
        for path in files_under(rig.workspace.path()) {
            if path
                .file_name()
                .is_some_and(|name| name == "diagnostic.txt")
            {
                continue;
            }
            let text =
                String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).to_lowercase();
            for fragment in ["only report the cause", "keep this line private"] {
                assert!(!text.contains(fragment), "{} holds it", path.display());
            }
        }
    })
    .await
    .unwrap();
}

/// R16: a provider-reported non-completing terminal reason (`Cancelled`, `MaxTokens`) after
/// partial text of an addressed turn publishes none of it: not to the spool, the structured
/// yield (result store), the Visit artifacts or the journal; the receipt is never `Replied`.
#[tokio::test]
async fn a_provider_reported_non_completing_stop_publishes_no_addressed_text() {
    for stop in [StopReason::Cancelled, StopReason::MaxTokens] {
        tokio::time::timeout(HANG_BACKSTOP, async {
            let (mut rig, first) = Rig::start().await;
            let command = rig.command("provider-cancelled");
            let second = rig.attach(&command, first).await;
            second
                .send(vec![
                    StreamChunk::Text {
                        // Passes the echo classifier: only the terminal reason withholds it.
                        content: "PARTIAL-SENTINEL the diagnostic file looks fine so far".into(),
                        parent_tool_use_id: None,
                    },
                    StreamChunk::TurnComplete {
                        stop_reason: stop.clone(),
                        explicit_terminal: true,
                    },
                ])
                .unwrap();
            rig.worker_ended().await;
            let mut yielded = Vec::new();
            if let Some(rx) = rig.handle.yield_rx.as_mut() {
                while let Ok(item) = rx.try_recv() {
                    yielded.push(item);
                }
            }
            for item in &yielded {
                assert!(
                    !item.contains("PARTIAL-SENTINEL")
                        && !item.to_lowercase().contains("report the cause"),
                    "{stop:?}: the structured yield carries addressed text: {item}"
                );
            }
            let status = rig
                .history
                .engage_status(&rig.target, &command.correlation)
                .await
                .unwrap();
            assert!(
                !matches!(status, Some(LocalEngageStatus::Replied { .. })),
                "{stop:?}: {status:?}"
            );
            for path in files_under(rig.workspace.path()) {
                if path
                    .file_name()
                    .is_some_and(|name| name == "diagnostic.txt")
                {
                    continue;
                }
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default())
                    .to_lowercase();
                for fragment in ["partial-sentinel", "only report the cause"] {
                    assert!(
                        !text.contains(fragment),
                        "{stop:?}: {} holds {fragment}",
                        path.display()
                    );
                }
            }
        })
        .await
        .unwrap();
    }
}

/// R17: an addressed turn is completed only by an explicit terminal record and no error in the
/// stream: partial text followed by an `Error` and then a (synthetic) `EndTurn`, or by an end of
/// stream with no terminal at all, publishes no text and never settles `Replied`.
#[tokio::test]
async fn an_addressed_stream_failure_overrides_the_stop_reason() {
    let partial = || StreamChunk::Text {
        content: "PARTIAL-SENTINEL the diagnostic file looks fine so far".into(),
        parent_tool_use_id: None,
    };
    let cases: Vec<(&str, Vec<StreamChunk>)> = vec![
        (
            "error-then-endturn",
            vec![
                partial(),
                StreamChunk::Error {
                    content: "read error".into(),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ],
        ),
        ("no-terminal", vec![partial()]),
    ];
    for (name, chunks) in cases {
        tokio::time::timeout(HANG_BACKSTOP, async {
            let (mut rig, first) = Rig::start().await;
            let command = rig.command("stream-failure");
            let second = rig.attach(&command, first).await;
            second.send(chunks).unwrap();
            rig.worker_ended().await;
            let mut yielded = Vec::new();
            if let Some(rx) = rig.handle.yield_rx.as_mut() {
                while let Ok(item) = rx.try_recv() {
                    yielded.push(item);
                }
            }
            assert!(
                yielded
                    .iter()
                    .all(|item| !item.contains("PARTIAL-SENTINEL")),
                "{name}: yield {yielded:?}"
            );
            let status = rig
                .history
                .engage_status(&rig.target, &command.correlation)
                .await
                .unwrap();
            assert!(
                !matches!(status, Some(LocalEngageStatus::Replied { .. })),
                "{name}: {status:?}"
            );
            for path in files_under(rig.workspace.path()) {
                if path.file_name().is_some_and(|n| n == "diagnostic.txt") {
                    continue;
                }
                let text =
                    String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).to_string();
                assert!(
                    !text.contains("PARTIAL-SENTINEL"),
                    "{name}: {} holds the partial text",
                    path.display()
                );
            }
        })
        .await
        .unwrap();
    }
}

// ---------------------------------------------------------------------------------------
// engage-unknown-sent-copy: an operator instruction that ends Unknown ends its obligation as
// an uncertainty notice, never a violation.
// ---------------------------------------------------------------------------------------

/// The obligation facts of one correlation in the journal.
struct ObligationRows {
    accepted: usize,
    discharged: usize,
    violated: usize,
    uncertain: usize,
}

fn obligation_rows(
    rows: &[JournalEntry],
    attempt: &AgentId,
    correlation: &CorrelationId,
) -> ObligationRows {
    let mut seen = ObligationRows {
        accepted: 0,
        discharged: 0,
        violated: 0,
        uncertain: 0,
    };
    for row in rows {
        match &row.record {
            JournalRecord::ObligationAccepted {
                node,
                correlation_id,
            } if node == attempt && correlation_id == correlation => seen.accepted += 1,
            JournalRecord::ObligationDischarged {
                node,
                correlation_id,
            } if node == attempt && correlation_id == correlation => seen.discharged += 1,
            JournalRecord::ObligationViolation {
                node,
                correlation_id,
            } if node == attempt && correlation_id == correlation => seen.violated += 1,
            JournalRecord::Room(rustain::domain::models::RoomEvent::ObligationUncertain {
                node,
                correlation_id,
            }) if node == attempt && correlation_id == correlation => seen.uncertain += 1,
            _ => {}
        }
    }
    seen
}

/// AC7: after a real dispatch whose turn ends partial (`Unknown`), the obligation of the
/// worker's terminal transition is the notice; an exact reply (positive control) discharges it
/// instead; a second explicit instruction is a new correlation and the first is never resent.
#[tokio::test]
async fn an_unknown_operator_instruction_ends_as_a_notice_and_a_reply_as_a_discharge() {
    for (stop, name) in [
        (StopReason::MaxTokens, "unknown"),
        (StopReason::EndTurn, "replied"),
    ] {
        tokio::time::timeout(HANG_BACKSTOP, async {
            let (mut rig, first) = Rig::start().await;
            let command = rig.command(name);
            let second = rig.attach(&command, first).await;
            let text = if stop == StopReason::EndTurn {
                REPLY
            } else {
                "partial"
            };
            second
                .send(vec![
                    StreamChunk::Text {
                        content: text.into(),
                        parent_tool_use_id: None,
                    },
                    StreamChunk::TurnComplete {
                        stop_reason: stop.clone(),
                        explicit_terminal: true,
                    },
                ])
                .unwrap();
            rig.worker_ended().await;
            let rows = rig.journal.load().await.expect("journal parses");
            let seen = obligation_rows(&rows, &rig.target.attempt, &command.correlation);
            assert_eq!(seen.accepted, 1, "{name}");
            assert_eq!(seen.violated, 0, "{name}: never a violation");
            if stop == StopReason::EndTurn {
                assert_eq!((seen.discharged, seen.uncertain), (1, 0), "{name}");
            } else {
                assert_eq!((seen.discharged, seen.uncertain), (0, 1), "{name}");
                let status = rig
                    .history
                    .engage_status(&rig.target, &command.correlation)
                    .await
                    .unwrap();
                assert!(
                    matches!(status, Some(LocalEngageStatus::Unknown)),
                    "{status:?}"
                );
            }
            rig.assert_journal_holds_no_instruction();
        })
        .await
        .unwrap();
    }
}

/// AC7 (second instruction): after an `Unknown` the worker still runs; a second explicit
/// instruction is a NEW correlation, is attached to the next boundary exactly once, and the
/// first instruction's text is never sent again.
#[tokio::test]
async fn a_second_instruction_after_unknown_is_a_new_correlation_and_the_first_is_never_resent() {
    tokio::time::timeout(HANG_BACKSTOP, async {
        let (mut rig, first) = Rig::start().await;
        let command = rig.command("first-unknown");
        let second = rig.attach(&command, first).await;
        // The addressed turn ends with a tool call: the receipt settles Unknown.
        second.send(tool_batch()).unwrap();
        let third = rig.next_request().await;
        let status = rig
            .history
            .engage_status(&rig.target, &command.correlation)
            .await
            .unwrap();
        assert!(
            matches!(status, Some(LocalEngageStatus::Unknown)),
            "{status:?}"
        );
        // A new explicit instruction while the worker still runs.
        let again = LocalEngageCommand {
            target: rig.target.clone(),
            correlation: CorrelationId::new("second-explicit"),
            text: "Second instruction: name the file.".into(),
        };
        let submitted = rig
            .history
            .engage_submit(again.clone(), &rig.registry, &rig.bus, &rig.writer)
            .await;
        assert_eq!(submitted.unwrap(), LocalEngageStatus::Accepted);
        third.send(tool_batch()).unwrap();
        let fourth = rig.next_request().await;
        let carrying = rig
            .seen
            .iter()
            .filter(|request| {
                request
                    .iter()
                    .any(|m| m.content.contains("Second instruction"))
            })
            .count();
        assert_eq!(
            carrying, 1,
            "the second instruction rides exactly one request"
        );
        fourth.send(final_reply()).unwrap();
        rig.worker_ended().await;
        let second_status = rig
            .history
            .engage_status(&rig.target, &again.correlation)
            .await
            .unwrap();
        assert!(
            matches!(second_status, Some(LocalEngageStatus::Replied { .. })),
            "{second_status:?}"
        );
        let rows = rig.journal.load().await.unwrap();
        let first_rows = obligation_rows(&rows, &rig.target.attempt, &command.correlation);
        let second_rows = obligation_rows(&rows, &rig.target.attempt, &again.correlation);
        assert_eq!((first_rows.uncertain, first_rows.violated), (1, 0));
        assert_eq!(
            (
                second_rows.discharged,
                second_rows.violated,
                second_rows.uncertain
            ),
            (1, 0, 0)
        );
        assert_ne!(command.correlation, again.correlation);
    })
    .await
    .unwrap();
}

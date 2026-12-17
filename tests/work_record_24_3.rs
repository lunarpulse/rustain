//! Story 24.3 witnesses: the durable per-task work record (ADR-24-3-01).
//!
//! Turn-level tests drive the real turn producer (`run_turn`) with a real `FileSystemStorage`
//! in a private temp data root, a scripted provider, the real hook seam and the real recorder;
//! the front-door tests run the real `rustain ask` binary against a loopback provider. Nothing
//! here touches the operator's data directory.
#![cfg(unix)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{NoOpApprovalPersistence, NoOpSecurity, NoOpToolSet};
use rustain::domain::errors::{ProviderError, StorageError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::hooks::{HookEvidence, HookOutcome, HookPhase, HookRequest};
use rustain::domain::models::pricing::PricingConfig;
use rustain::domain::models::sandbox::{
    SandboxProvenance, SandboxScope, SandboxSession, SandboxStatus,
};
use rustain::domain::models::work_record as wr;
use rustain::domain::models::{
    CompletionOptions, Conversation, EscalationReason, Message, ModelTier, StopReason, StreamChunk,
    TokenUsage, UsageInfo, UsageLedgerEntry, UsageProvenance,
};
use rustain::domain::ports::{
    HookRunner, HookUnsettled, LedgerReadMode, StreamingProvider, UsageLedgerPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::model_router::ResolvedModel;
use rustain::domain::services::tool_scheduler::{ToolScheduler, TurnHooks};
use rustain::infrastructure::runtime::turn::{HookScope, run_turn, with_hooks};
use rustain::infrastructure::runtime::work_record::{WorkScope, with_work_record};
use tokio_util::sync::CancellationToken;

const SENTINEL: &str = "SENTINEL-d7e4a1-never-in-a-record";

// ---- scripted providers and ledgers --------------------------------------------------------

struct Replies(Mutex<VecDeque<Vec<StreamChunk>>>);

#[async_trait]
impl StreamingProvider for Replies {
    async fn stream_completion(
        &self,
        _: Vec<Message>,
        _: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        let chunks = self.0.lock().unwrap().pop_front().expect("scripted reply");
        Ok(Box::pin(stream::iter(chunks)))
    }
    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "replies".into()
    }
    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// An in-memory usage ledger that keeps every appended row.
#[derive(Default)]
struct Rows(Mutex<Vec<UsageLedgerEntry>>);

#[async_trait]
impl UsageLedgerPort for Rows {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
    async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn read_since(
        &self,
        _: i64,
        _: LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn usage(input: u32, output: u32) -> StreamChunk {
    StreamChunk::Usage {
        usage: UsageInfo {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: Some(1),
            cache_read_input_tokens: Some(2),
            reasoning_tokens: Some(1),
            counters_observed: true,
        },
        session_id: None,
    }
}

fn answer(text: &str, input: u32, output: u32) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Text {
            content: text.into(),
            parent_tool_use_id: None,
        },
        usage(input, output),
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
    ]
}

/// A stop-only runner scripted per run.
struct Scripted {
    outcomes: Mutex<VecDeque<HookOutcome>>,
    runs: AtomicUsize,
}

#[async_trait]
impl HookRunner for Scripted {
    fn is_registered(&self, phase: HookPhase) -> bool {
        phase == HookPhase::OnStop
    }
    async fn run(&self, _: HookRequest) -> HookOutcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(HookOutcome::Passed)
    }
    async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
        Ok(())
    }
}

// ---- the rig ---------------------------------------------------------------------------------

struct Rig {
    _dir: tempfile::TempDir,
    sessions: PathBuf,
    workspace: PathBuf,
    storage: Arc<FileSystemStorage>,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let sessions = dir.path().join("sessions");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = std::fs::canonicalize(workspace).unwrap();
    let storage = Arc::new(FileSystemStorage::with_workspace_root(
        sessions.clone(),
        workspace.clone(),
    ));
    Rig {
        _dir: dir,
        sessions,
        workspace,
        storage,
    }
}

fn pricing() -> HashMap<String, PricingConfig> {
    let price = |input: f64, output: f64| PricingConfig {
        input_per_million: input,
        output_per_million: output,
        cache_creation_per_million: Some(3.0),
        cache_read_per_million: Some(0.5),
        reasoning_per_million: None,
    };
    HashMap::from([
        ("priced-model".to_owned(), price(1.0, 2.0)),
        ("fraction-model".to_owned(), price(0.4, 0.0)),
        ("fraction-up-model".to_owned(), price(0.6, 0.0)),
    ])
}

fn enforced(workspace: &Path) -> SandboxSession {
    SandboxSession {
        scope: SandboxScope {
            writable_roots: vec![workspace.to_path_buf(), PathBuf::from("/tmp")],
            network: false,
            off: false,
        },
        status: SandboxStatus::Enforced {
            abi: 6,
            network_enforced: true,
            unprotected: vec![],
            missing_roots: vec![],
            ipc_scoped: true,
            broad_roots: vec![],
            credentials_unprotected: false,
            exposed_config: vec![],
        },
        adapter: "landlock".into(),
        configured_roots: vec![],
        provenance: SandboxProvenance::default(),
    }
}

fn scope(rig: &Rig, surface: wr::Surface) -> WorkScope {
    WorkScope {
        surface,
        agent_id: "rustain".into(),
        parent_task: None,
        enabled: true,
        sandbox: Arc::new(enforced(&rig.workspace)),
        workspace: rig.workspace.clone(),
        pricing: Arc::new(pricing()),
        authority: None,
    }
}

fn user_message(text: &str) -> Message {
    Message {
        role: rustain::domain::models::MessageRole::User,
        content: text.into(),
        images: vec![],
        tool_results: vec![],
        tool_uses: vec![],
        context_prefix: None,
        reasoning_content: None,
        provider_replay: vec![],
    }
}

/// Run one turn of `session` and return everything it published.
async fn drive(
    rig: &Rig,
    session: &str,
    model: &str,
    replies: Vec<Vec<StreamChunk>>,
    hooks: Option<Arc<Scripted>>,
    scope: Option<WorkScope>,
    rows: Arc<Rows>,
) -> Vec<AppEvent> {
    let runner = hooks.map(|runner| runner as Arc<dyn HookRunner>);
    drive_observed(rig, session, model, replies, runner, scope, rows, |_| ()).await
}

/// [`drive`] with a hook runner of any kind and an observer called with each event at the moment
/// it is received.
#[allow(clippy::too_many_arguments)]
async fn drive_observed(
    rig: &Rig,
    session: &str,
    model: &str,
    replies: Vec<Vec<StreamChunk>>,
    hooks: Option<Arc<dyn HookRunner>>,
    scope: Option<WorkScope>,
    rows: Arc<Rows>,
    mut observe: impl FnMut(&AppEvent),
) -> Vec<AppEvent> {
    let security = Arc::new(NoOpSecurity);
    let tools = Arc::new(NoOpToolSet);
    let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval, 16);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // A later turn of a session starts from the history its store accepted.
    use rustain::domain::ports::StoragePort;
    let conversation = match rig.storage.load_conversation(session).await {
        Ok(Some(loaded)) => loaded.capture(),
        _ => Conversation {
            id: session.to_owned(),
            ..Default::default()
        },
    };
    let turn = run_turn(
        Arc::new(Replies(Mutex::new(replies.into()))),
        vec![user_message(&format!("prompt {SENTINEL}"))],
        CompletionOptions {
            reasoning: rustain::domain::models::Reasoning::default(),
            session_id: None,
            model: model.into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        scheduler,
        session.into(),
        rig.storage.clone(),
        conversation,
        None,
        None,
        CancellationToken::new(),
        rows.clone(),
        ResolvedModel {
            model: model.into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        session.into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    );
    let turn = with_work_record(scope, turn);
    let hook_scope = hooks.map(|runner| HookScope::Active(TurnHooks::new(runner)));
    let driven = tokio::spawn(with_hooks(hook_scope, turn));
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        observe(&event);
        if let AppEvent::HookRepair { ack, .. } = event {
            let _ = ack.send(Ok(()));
        } else {
            events.push(event);
        }
    }
    driven.await.unwrap();
    events
}

/// A runner whose `stop_and_join` takes a while: anything published meanwhile is published before
/// the task could have been finished.
struct SlowStop {
    gated: bool,
}

#[async_trait]
impl HookRunner for SlowStop {
    fn is_registered(&self, phase: HookPhase) -> bool {
        self.gated && phase == HookPhase::OnStop
    }
    async fn run(&self, _: HookRequest) -> HookOutcome {
        HookOutcome::Passed
    }
    async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        Ok(())
    }
}

fn record_files(rig: &Rig, session: &str) -> Vec<PathBuf> {
    let dir = rig.sessions.join(session).join("work-record");
    let Ok(read) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut files: Vec<PathBuf> = read
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
}

fn records(rig: &Rig, session: &str) -> Vec<wr::Record> {
    record_files(rig, session)
        .iter()
        .map(|file| wr::read(&std::fs::read(file).unwrap()).expect("a readable record"))
        .collect()
}

fn only(rig: &Rig, session: &str) -> wr::Record {
    let mut all = records(rig, session);
    assert_eq!(all.len(), 1, "exactly one record per task");
    all.remove(0)
}

fn kinds(record: &wr::Record) -> Vec<&'static str> {
    record.frames.iter().map(|f| f.body.kind()).collect()
}

fn costs(record: &wr::Record) -> Vec<&wr::CostBody> {
    record
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Cost(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn hook_frames(record: &wr::Record) -> Vec<&wr::HookBody> {
    record
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Hook(h) => Some(h),
            _ => None,
        })
        .collect()
}

// ---- AC1 / AC2 -------------------------------------------------------------------------------

#[tokio::test]
async fn a_producer_turn_leaves_one_begin_and_one_end_with_a_random_task_id() {
    let rig = rig();
    drive(
        &rig,
        "s-one",
        "priced-model",
        vec![answer("hello", 3, 2)],
        None,
        Some(scope(&rig, wr::Surface::Daemon)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-one");
    assert_eq!(kinds(&record).first(), Some(&"begin"));
    assert_eq!(kinds(&record).last(), Some(&"end"));
    assert_eq!(kinds(&record).iter().filter(|k| **k == "begin").count(), 1);
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
    let task = record.task().unwrap().as_str().to_owned();
    assert_eq!(task.len(), 32);
    assert!(
        !task.contains("sone") && !SENTINEL.contains(&task),
        "the id is random, never derived from content"
    );
    // A second turn is another task with another id.
    drive(
        &rig,
        "s-one",
        "priced-model",
        vec![answer("again", 3, 2)],
        None,
        Some(scope(&rig, wr::Surface::Daemon)),
        Arc::default(),
    )
    .await;
    let all = records(&rig, "s-one");
    assert_eq!(all.len(), 2);
    assert_ne!(all[0].task(), all[1].task());
}

/// AC1 (B): a surface that received the final completion can already read the finished record,
/// on the plain release path and on the operator-gated one.
#[tokio::test]
async fn the_final_completion_is_published_only_after_end_is_durable() {
    for gated in [false, true] {
        let rig = rig();
        let session = format!("s-final-{gated}");
        let seen: Arc<Mutex<Vec<Vec<&'static str>>>> = Arc::default();
        let observed = Arc::clone(&seen);
        #[cfg(feature = "test-instrumentation")]
        let sync_at_terminal: Arc<Mutex<Vec<u64>>> = Arc::default();
        #[cfg(feature = "test-instrumentation")]
        let sync_observed = Arc::clone(&sync_at_terminal);
        let (sessions, name) = (rig.sessions.clone(), session.clone());
        let events = drive_observed(
            &rig,
            &session,
            "priced-model",
            vec![answer("hello", 3, 2)],
            Some(Arc::new(SlowStop { gated })),
            Some(scope(&rig, wr::Surface::Daemon)),
            Arc::default(),
            move |event| {
                if matches!(
                    event,
                    AppEvent::ProviderChunk {
                        chunk: StreamChunk::TurnComplete { .. },
                        ..
                    }
                ) {
                    let dir = sessions.join(&name).join("work-record");
                    let files: Vec<_> = std::fs::read_dir(dir)
                        .map(|d| {
                            d.flatten()
                                .map(|e| e.path())
                                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut kinds = Vec::new();
                    for file in files {
                        if let Ok(record) = wr::read(&std::fs::read(file).unwrap()) {
                            kinds.push(record.frames.last().map_or("none", |f| f.body.kind()));
                        }
                    }
                    observed.lock().unwrap().push(kinds);
                    #[cfg(feature = "test-instrumentation")]
                    sync_observed
                        .lock()
                        .unwrap()
                        .push(rustain::adapters::filesystem::record_syncs(&name));
                }
            },
        )
        .await;
        let completes = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AppEvent::ProviderChunk {
                        chunk: StreamChunk::TurnComplete { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(completes, 1, "gated={gated}");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![vec!["end"]],
            "the record read at the moment the terminal arrived ends in `end` (gated={gated})"
        );
        // And the `end` was already synced (not merely appended): no fsync follows the terminal.
        #[cfg(feature = "test-instrumentation")]
        assert_eq!(
            *sync_at_terminal.lock().unwrap(),
            vec![rustain::adapters::filesystem::record_syncs(&session)],
            "an fsync of the record happened after the terminal was published (gated={gated})"
        );
    }
}

#[tokio::test]
async fn a_turn_with_no_scope_or_recording_off_is_not_recorded() {
    let rig = rig();
    drive(
        &rig,
        "s-none",
        "priced-model",
        vec![answer("a", 1, 1)],
        None,
        None,
        Arc::default(),
    )
    .await;
    assert!(records(&rig, "s-none").is_empty());
    let mut off = scope(&rig, wr::Surface::Ask);
    off.enabled = false;
    drive(
        &rig,
        "s-off",
        "priced-model",
        vec![answer("a", 1, 1)],
        None,
        Some(off),
        Arc::default(),
    )
    .await;
    assert!(records(&rig, "s-off").is_empty());
}

#[tokio::test]
async fn agent_and_model_match_the_serving_calls() {
    let rig = rig();
    drive(
        &rig,
        "s-agent",
        "priced-model",
        vec![answer("x", 4, 3)],
        None,
        Some(scope(&rig, wr::Surface::Tui)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-agent");
    let begin = record.begin().unwrap();
    assert_eq!(begin.agent.surface, wr::Surface::Tui);
    assert_eq!(begin.agent.id, "rustain");
    assert!(begin.agent.parent_task.is_none());
    assert_eq!(begin.model.provider, "replies");
    assert_eq!(begin.model.model, "priced-model");
    assert_eq!(begin.model.tier, wr::Tier::CheapAgentic);
    for cost in costs(&record) {
        assert_eq!(cost.model, "priced-model");
        assert_eq!(cost.provider, "replies");
    }
}

/// A recorder over `rig`'s real store for a persisted session, begun on `primary`.
async fn begun(
    rig: &Rig,
    session: &str,
    primary: &str,
) -> Arc<rustain::infrastructure::runtime::work_record::TaskRecorder> {
    begun_in(rig, session, primary, scope(rig, wr::Surface::Ask)).await
}

async fn begun_in(
    rig: &Rig,
    session: &str,
    primary: &str,
    scope: WorkScope,
) -> Arc<rustain::infrastructure::runtime::work_record::TaskRecorder> {
    use rustain::domain::ports::StoragePort;
    let conversation = Conversation {
        id: session.to_owned(),
        ..Default::default()
    };
    // A second task of the same session finds it persisted already.
    let _ = rig.storage.save_conversation(&conversation).await;
    let recorder = rustain::infrastructure::runtime::work_record::TaskRecorder::new(
        Arc::new(scope),
        rig.storage
            .work_records()
            .expect("the store keeps work records"),
        session.into(),
        tokio::sync::mpsc::unbounded_channel().0,
    );
    recorder
        .begin(rustain::infrastructure::runtime::work_record::BeginInfo {
            provider: "replies".into(),
            model: primary.into(),
            tier: wr::Tier::CheapAgentic,
            mode: rustain::domain::models::PermissionMode::Normal,
            hooks_installed: false,
        })
        .await;
    recorder
}

fn row(model: &str, provider: &str, tokens_in: u32) -> UsageLedgerEntry {
    UsageLedgerEntry {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        session_id: "s".into(),
        conversation_id: "s".into(),
        provider_id: provider.into(),
        model: model.into(),
        tier: ModelTier::CheapAgentic,
        step_kind: None,
        escalation_reason: EscalationReason::None,
        usage: TokenUsage {
            tokens_in,
            tokens_out: 1,
            parent_ctx: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
        },
        provenance: Some(UsageProvenance::Observed),
        child: None,
    }
}

#[tokio::test]
async fn a_failover_appends_a_model_frame() {
    // A call served by another model than the last, as after a failover, appends a `model` frame
    // before its cost frame, and every cost frame names the model that served its call.
    let rig = rig();
    let recorder = begun(&rig, "s-fo", "priced-model").await;
    let ledger = Rows::default();
    for (model, provider) in [
        ("priced-model", "replies"),
        ("priced-model", "replies"),
        ("fraction-model", "backup"),
    ] {
        let entry = row(model, provider, 3);
        recorder.call_admitted(rustain::domain::models::PermissionMode::Normal);
        recorder.claim_row(&entry);
        ledger.append(entry.clone()).await.unwrap();
        recorder.call_settled(&entry, true);
    }
    recorder.finish(false, "s", &ledger).await;
    let record = only(&rig, "s-fo");
    assert_eq!(
        kinds(&record),
        ["begin", "cost", "cost", "model", "cost", "end"],
        "one model frame, at the switch"
    );
    let frames: Vec<_> = record.frames.iter().collect();
    let wr::Body::Model(model) = &frames[3].body else {
        unreachable!()
    };
    assert_eq!(
        (model.model.provider.as_str(), model.model.model.as_str()),
        ("backup", "fraction-model")
    );
    assert_eq!(model.call, 2, "the first call it serves");
    let served: Vec<_> = costs(&record).iter().map(|c| c.model.clone()).collect();
    assert_eq!(served, ["priced-model", "priced-model", "fraction-model"]);
}

#[tokio::test]
async fn an_interrupted_call_marks_the_record_incomplete() {
    let rig = rig();
    let recorder = begun(&rig, "s-int", "priced-model").await;
    let ledger = Rows::default();
    recorder.call_admitted(rustain::domain::models::PermissionMode::Normal);
    recorder.finish(true, "s", &ledger).await;
    let record = only(&rig, "s-int");
    let end = record.end().unwrap();
    assert_eq!(end.outcome, wr::EndOutcome::Cancelled);
    assert!(end.gaps.contains(&wr::Gap::InterruptedCall));
    assert!(!end.complete);
    assert!(costs(&record).is_empty());
}

#[tokio::test]
async fn a_mode_change_appends_a_sandbox_frame() {
    use rustain::domain::models::PermissionMode;
    let rig = rig();
    let recorder = begun(&rig, "s-mode", "priced-model").await;
    recorder.call_admitted(PermissionMode::Normal);
    recorder.call_admitted(PermissionMode::Plan);
    recorder.call_admitted(PermissionMode::Plan);
    recorder.finish(false, "s", &Rows::default()).await;
    let record = only(&rig, "s-mode");
    let snapshots: Vec<_> = record
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Sandbox(b) => Some(b),
            _ => None,
        })
        .collect();
    assert_eq!(
        snapshots.len(),
        1,
        "a change appends one snapshot, an unchanged mode none"
    );
    assert_eq!(snapshots[0].mode, wr::Mode::Plan);
    assert_eq!(snapshots[0].sandbox.policy, wr::PolicyClass::ReadOnly);
    assert!(snapshots[0].sandbox.roots.is_empty());
    assert_eq!(record.begin().unwrap().mode, wr::Mode::Normal);
}

// ---- AC6 -------------------------------------------------------------------------------------

#[tokio::test]
async fn each_cost_frame_equals_the_ledger_row_appended_for_its_call() {
    let rig = rig();
    let rows: Arc<Rows> = Arc::default();
    drive(
        &rig,
        "s-cost",
        "priced-model",
        vec![answer("x", 100, 50)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        rows.clone(),
    )
    .await;
    let record = only(&rig, "s-cost");
    let appended = rows.0.lock().unwrap().clone();
    let frames = costs(&record);
    assert_eq!(frames.len(), appended.len());
    assert_eq!(appended.len(), 1);
    let (frame, row) = (frames[0], &appended[0]);
    assert_eq!(frame.tokens.input, row.usage.tokens_in);
    assert_eq!(frame.tokens.output, row.usage.tokens_out);
    assert_eq!(frame.tokens.cache_creation, row.usage.cache_creation_tokens);
    assert_eq!(frame.tokens.cache_read, row.usage.cache_read_tokens);
    assert_eq!(frame.tokens.reasoning, row.usage.reasoning_tokens);
    assert_eq!(frame.model, row.model);
    // The money is the ledger arithmetic, converted once: 100 in at $1/M, 49 plain output and 1
    // reasoning at $2/M, 1 cache write at $3/M, 2 cache reads at $0.5/M.
    let usd = rustain::domain::services::cost_calculator::cost_for_entry(row, &pricing()).unwrap();
    assert_eq!(frame.cost_micros, wr::micros_from_usd(usd));
    assert!(frame.priced);
    let end = record.end().unwrap();
    assert_eq!(end.totals.calls, 1);
    assert_eq!(Some(end.totals.cost_micros), frame.cost_micros);
    assert!(end.complete && end.gaps.is_empty());
    assert_eq!(frame.provenance, wr::Provenance::Observed);
}

#[tokio::test]
async fn an_unpriced_model_records_unpriced_not_zero() {
    let rig = rig();
    drive(
        &rig,
        "s-unpriced",
        "mystery-model",
        vec![answer("x", 10, 5)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-unpriced");
    let frame = costs(&record)[0];
    assert!(!frame.priced);
    assert_eq!(frame.cost_micros, None);
    let end = record.end().unwrap();
    assert_eq!(end.totals.unpriced_calls, 1);
    assert_eq!(end.totals.cost_micros, 0);
    // Written as `null`, never `0`.
    let text = std::fs::read_to_string(&record_files(&rig, "s-unpriced")[0]).unwrap();
    assert!(text.contains("\"cost_micros\":null"));
}

#[tokio::test]
async fn fractional_micro_dollars_round_per_call_and_sum_the_integers() {
    // 0.4 micro-USD a call rounds to 0 each, so three calls total 0, not 1.
    let one = |tokens: u32| TokenUsage {
        tokens_in: tokens,
        tokens_out: 0,
        parent_ctx: 0,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        reasoning_tokens: None,
    };
    let entry = |tokens: u32| UsageLedgerEntry {
        timestamp_ms: 1,
        session_id: "s".into(),
        conversation_id: "s".into(),
        provider_id: "replies".into(),
        model: "fraction-model".into(),
        tier: ModelTier::CheapAgentic,
        step_kind: None,
        escalation_reason: EscalationReason::None,
        usage: one(tokens),
        provenance: Some(UsageProvenance::Observed),
        child: None,
    };
    let priced = |tokens: u32| {
        wr::micros_from_usd(
            rustain::domain::services::cost_calculator::cost_for_entry(&entry(tokens), &pricing())
                .unwrap(),
        )
    };
    assert_eq!(priced(1), Some(0), "0.4 rounds down");
    assert_eq!((0..3).filter_map(|_| priced(1)).sum::<u64>(), 0);
    // 0.5 micro-USD (the f64 product of 1 token at 0.5/M) rounds half up.
    assert_eq!(wr::micros_from_usd(0.0000005), Some(1));
    assert_eq!(wr::micros_from_usd(0.0000004), Some(0));
    // And through a real turn: three settled calls each round to 0 and total 0.
    let rig = rig();
    drive(
        &rig,
        "s-frac",
        "fraction-model",
        vec![vec![
            StreamChunk::Text {
                content: "x".into(),
                parent_tool_use_id: None,
            },
            StreamChunk::Usage {
                usage: UsageInfo {
                    input_tokens: 1,
                    output_tokens: 0,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                    reasoning_tokens: None,
                    counters_observed: true,
                },
                session_id: None,
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            },
        ]],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-frac");
    assert_eq!(costs(&record)[0].cost_micros, Some(0));
    assert_eq!(record.end().unwrap().totals.cost_micros, 0);
}

/// AC6, in ONE record: three settlements of 0.4 micro-USD each persist three per-call integers
/// (0) and a terminal sum of 0 (a recorder that sums the fractions first and rounds once would
/// write 1); three of 0.6 persist three 1s and a sum of 3 (it would write 2).
#[tokio::test]
async fn three_fractional_settlements_in_one_record_round_per_call() {
    use rustain::domain::models::PermissionMode::Normal;
    for (model, per_call, total) in [("fraction-model", 0u64, 0u64), ("fraction-up-model", 1, 3)] {
        let rig = rig();
        let session = format!("s-three-{model}");
        let recorder = begun(&rig, &session, model).await;
        for _ in 0..3 {
            recorder.call_admitted(Normal);
            let entry = row(model, "replies", 1);
            recorder.claim_row(&entry);
            recorder.call_settled(&entry, true);
        }
        recorder.finish(false, "s", &Rows::default()).await;
        let record = only(&rig, &session);
        let persisted: Vec<_> = costs(&record).iter().map(|c| c.cost_micros).collect();
        assert_eq!(persisted, vec![Some(per_call); 3], "{model}");
        let end = record.end().unwrap();
        assert_eq!(end.totals.cost_micros, total, "{model}");
        assert_eq!(end.totals.calls, 3);
    }
}

#[tokio::test]
async fn two_overlapping_tasks_are_charged_only_their_own_calls() {
    use rustain::domain::models::PermissionMode::Normal;
    let rig = rig();
    let a = begun(&rig, "s-overlap", "priced-model").await;
    let b = begun(&rig, "s-overlap", "fraction-model").await;
    let ledger = Rows::default();
    // The two tasks' calls interleave in one session ledger.
    let (row_a1, row_b1, row_a2) = (
        row("priced-model", "replies", 11),
        row("fraction-model", "replies", 22),
        row("priced-model", "replies", 33),
    );
    a.call_admitted(Normal);
    b.call_admitted(Normal);
    for (task, entry) in [(&a, &row_a1), (&b, &row_b1)] {
        task.claim_row(entry);
        ledger.append(entry.clone()).await.unwrap();
    }
    b.call_settled(&row_b1, true);
    a.call_settled(&row_a1, true);
    a.call_admitted(Normal);
    a.claim_row(&row_a2);
    ledger.append(row_a2.clone()).await.unwrap();
    a.call_settled(&row_a2, true);
    let (fa, fb) = tokio::join!(a.finish(false, "s", &ledger), b.finish(false, "s", &ledger));
    let _ = (fa, fb);
    let all = records(&rig, "s-overlap");
    assert_eq!(all.len(), 2);
    for record in &all {
        let model = record.begin().unwrap().model.model.clone();
        let frames = costs(record);
        let want: &[u32] = if model == "priced-model" {
            &[11, 33]
        } else {
            &[22]
        };
        assert_eq!(
            frames.iter().map(|c| c.tokens.input).collect::<Vec<_>>(),
            want,
            "{model}"
        );
        assert!(frames.iter().all(|c| c.model == model));
        assert!(
            record.end().unwrap().complete,
            "the other task's row is not this task's gap"
        );
    }
}

/// A ledger that also receives a row no task claims, while the turn runs.
struct Stray(Rows);

#[async_trait]
impl UsageLedgerPort for Stray {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        let mut stray = entry.clone();
        stray.model = "aux-model".into();
        stray.usage.tokens_in = 999;
        self.0.append(entry).await?;
        self.0.append(stray).await
    }
    async fn read_session(&self, s: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        self.0.read_session(s).await
    }
    async fn read_since(
        &self,
        s: i64,
        m: LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        self.0.read_since(s, m).await
    }
}

#[tokio::test]
async fn a_row_no_task_claims_is_a_named_gap_never_charged() {
    let rig = rig();
    let security = Arc::new(NoOpSecurity);
    let tools = Arc::new(NoOpToolSet);
    let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval, 16);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let conversation = Conversation {
        id: "s-gap".into(),
        ..Default::default()
    };
    let turn = run_turn(
        Arc::new(Replies(Mutex::new(vec![answer("x", 5, 5)].into()))),
        vec![user_message("hi")],
        CompletionOptions {
            reasoning: rustain::domain::models::Reasoning::default(),
            session_id: None,
            model: "priced-model".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        scheduler,
        "s-gap".into(),
        rig.storage.clone(),
        conversation,
        None,
        None,
        CancellationToken::new(),
        Arc::new(Stray(Rows::default())),
        ResolvedModel {
            model: "priced-model".into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        "s-gap".into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    );
    let task = tokio::spawn(with_work_record(Some(scope(&rig, wr::Surface::Ask)), turn));
    while rx.recv().await.is_some() {}
    task.await.unwrap();
    let record = only(&rig, "s-gap");
    let end = record.end().unwrap();
    assert!(end.gaps.contains(&wr::Gap::UnattributedRows));
    assert!(!end.complete);
    assert_eq!(
        costs(&record).len(),
        1,
        "the stray row is never charged to the task"
    );
    assert_eq!(costs(&record)[0].model, "priced-model");
}

// ---- AC5 -------------------------------------------------------------------------------------

fn scripted(outcomes: Vec<HookOutcome>) -> Arc<Scripted> {
    Arc::new(Scripted {
        outcomes: Mutex::new(outcomes.into()),
        runs: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn a_repair_is_flagged_and_bounded() {
    let rig = rig();
    let failed = HookOutcome::QualityFailed(HookEvidence {
        stdout: format!("assertion failed {SENTINEL}"),
        stderr: String::new(),
        truncated: true,
    });
    let runner = scripted(vec![failed, HookOutcome::Passed]);
    drive(
        &rig,
        "s-repair",
        "priced-model",
        vec![answer("first", 1, 1), answer("fixed", 1, 1)],
        Some(runner.clone()),
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-repair");
    assert_eq!(record.begin().unwrap().hooks, wr::HooksState::Installed);
    let hooks = hook_frames(&record);
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[0].outcome, wr::HookOutcomeName::QualityFailed);
    assert!(!hooks[0].repair);
    assert_eq!(
        hooks[0].evidence_len,
        Some(format!("assertion failed {SENTINEL}").len() as u32)
    );
    assert!(hooks[0].truncated && hooks[0].evidence_sha256.is_some());
    assert_eq!(hooks[1].outcome, wr::HookOutcomeName::Passed);
    assert!(hooks[1].repair, "the check after the one repair is flagged");
    assert_eq!(runner.runs.load(Ordering::SeqCst), 2, "one repair, bounded");
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
}

#[tokio::test]
async fn each_hook_outcome_class_is_recorded() {
    use rustain::domain::models::hooks::{HookFailure, HookIneligible, HookRefusal};
    let classes = [
        (HookOutcome::Passed, wr::HookOutcomeName::Passed, None),
        (
            HookOutcome::Refused(HookRefusal::ConfinementUnavailable("no landlock".into())),
            wr::HookOutcomeName::Refused,
            Some(wr::HookDetail::ConfinementUnavailable),
        ),
        (
            HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded),
            wr::HookOutcomeName::InfrastructureFailed,
            Some(wr::HookDetail::DeadlineExceeded),
        ),
        (
            HookOutcome::NotApplicable(HookIneligible::PlanMode),
            wr::HookOutcomeName::NotApplicable,
            Some(wr::HookDetail::PlanMode),
        ),
    ];
    for (index, (outcome, name, detail)) in classes.into_iter().enumerate() {
        let rig = rig();
        let session = format!("s-class-{index}");
        drive(
            &rig,
            &session,
            "priced-model",
            vec![answer("x", 1, 1)],
            Some(scripted(vec![outcome])),
            Some(scope(&rig, wr::Surface::Ask)),
            Arc::default(),
        )
        .await;
        let record = only(&rig, &session);
        let hooks = hook_frames(&record);
        assert_eq!(hooks.len(), 1, "{name:?}");
        assert_eq!((hooks[0].outcome, hooks[0].detail), (name, detail));
        assert_eq!(hooks[0].phase, wr::HookPhaseName::OnStop);
        assert!(hooks[0].evidence_len.is_none() && hooks[0].evidence_sha256.is_none());
    }
}

#[tokio::test]
async fn an_uninstalled_surface_records_not_installed_never_an_empty_pass() {
    let rig = rig();
    drive(
        &rig,
        "s-nohook",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(scope(&rig, wr::Surface::Acp)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-nohook");
    assert_eq!(record.begin().unwrap().hooks, wr::HooksState::NotInstalled);
    assert!(hook_frames(&record).is_empty());
}

// ---- AC4 -------------------------------------------------------------------------------------

#[tokio::test]
async fn an_enforcing_sandbox_is_recorded_with_roots_and_network() {
    let rig = rig();
    drive(
        &rig,
        "s-sb",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let record = only(&rig, "s-sb");
    let sandbox = &record.begin().unwrap().sandbox;
    assert!(sandbox.enforcing && !sandbox.off);
    assert_eq!(sandbox.policy, wr::PolicyClass::WorkspaceWrite);
    assert!(!sandbox.network);
    assert_eq!(sandbox.backend, "landlock");
    assert_eq!(sandbox.roots.len(), 2);
    let kinds: Vec<_> = sandbox.roots.iter().map(|r| r.kind).collect();
    assert!(kinds.contains(&wr::RootKind::Workspace) && kinds.contains(&wr::RootKind::Temp));
    assert!(
        sandbox
            .roots
            .iter()
            .all(|r| r.depth >= 1 && r.sha256.as_str().len() == 64)
    );
}

#[tokio::test]
async fn sandbox_off_is_recorded_off_not_omitted() {
    let rig = rig();
    let mut off = scope(&rig, wr::Surface::Ask);
    off.sandbox = Arc::new(SandboxSession::off());
    drive(
        &rig,
        "s-off2",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(off),
        Arc::default(),
    )
    .await;
    let sandbox = only(&rig, "s-off2").begin().unwrap().sandbox.clone();
    assert!(sandbox.off && !sandbox.enforcing);
    assert_eq!(sandbox.policy, wr::PolicyClass::Permissive);
    assert_eq!(sandbox.backend, "noop");
    assert!(sandbox.roots.is_empty());
}

#[tokio::test]
async fn an_unavailable_backend_is_recorded_not_enforcing() {
    let rig = rig();
    let mut unavailable = scope(&rig, wr::Surface::Ask);
    let mut session = enforced(&rig.workspace);
    session.status = SandboxStatus::Unavailable {
        reason: "no landlock".into(),
    };
    session.adapter = "auto".into();
    unavailable.sandbox = Arc::new(session);
    drive(
        &rig,
        "s-unavail",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(unavailable),
        Arc::default(),
    )
    .await;
    let sandbox = only(&rig, "s-unavail").begin().unwrap().sandbox.clone();
    assert!(!sandbox.enforcing && !sandbox.off);
    assert_eq!(
        sandbox.backend, "none",
        "the resolved backend (none), not the `auto` selector"
    );
    assert!(sandbox.network, "an unavailable backend restricts nothing");
}

/// AC4: the record names the sandbox that was resolved, from real composition
/// (`resolve_sandbox` on the running host), not the configured selector and not the bare request.
#[tokio::test]
async fn the_recorded_sandbox_is_the_resolved_one_not_the_configured_selector() {
    use rustain::domain::models::PermissionMode;
    use rustain::infrastructure::sandbox::{SandboxProbe, resolve_sandbox};
    let rig = rig();
    let mut saw_enforced = false;
    for (n, (adapter, network)) in [
        ("noop", true),
        ("noop", false),
        ("auto", true),
        ("auto", false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut config = rustain::domain::models::AppConfig::default();
        config.sandbox.adapter = adapter.into();
        config.sandbox.network = network;
        let resolved = resolve_sandbox(
            &config,
            &rig.workspace,
            PermissionMode::Normal,
            &SandboxProbe::detect(),
        )
        .expect("the sandbox resolves on this host");
        let status = resolved.session.status.clone();
        let mut scoped = scope(&rig, wr::Surface::Ask);
        scoped.sandbox = Arc::new(resolved.session);
        let session = format!("s-resolved-{n}");
        drive(
            &rig,
            &session,
            "priced-model",
            vec![answer("x", 1, 1)],
            None,
            Some(scoped),
            Arc::default(),
        )
        .await;
        let sandbox = only(&rig, &session).begin().unwrap().sandbox.clone();
        assert_ne!(
            sandbox.backend, "auto",
            "{adapter}: the selector is not a backend"
        );
        match status {
            SandboxStatus::Enforced {
                network_enforced, ..
            } => {
                saw_enforced = true;
                assert_eq!(sandbox.backend, "landlock");
                assert!(sandbox.enforcing && !sandbox.off);
                assert_eq!(
                    sandbox.network,
                    network || !network_enforced,
                    "network is open unless the resolved backend enforces its restriction"
                );
            }
            SandboxStatus::Off => {
                assert_eq!(
                    (sandbox.backend.as_str(), sandbox.enforcing, sandbox.off),
                    ("noop", false, true)
                );
                assert!(
                    sandbox.network,
                    "an off sandbox restricts nothing, whatever `network` says"
                );
            }
            other => {
                assert_eq!(sandbox.backend, "none", "{other:?}");
                assert!(!sandbox.enforcing && sandbox.network);
            }
        }
    }
    // A Landlock host (ABI >= 3) exercised the enforcing branch; any other host is covered by
    // the unavailable branch above and by the synthetic status below.
    eprintln!("landlock session exercised: {saw_enforced}");
    // The network a policy asks to close is still open when the backend cannot close it.
    let mut weak = enforced(&rig.workspace);
    weak.scope.network = false;
    if let SandboxStatus::Enforced {
        network_enforced, ..
    } = &mut weak.status
    {
        *network_enforced = false;
    }
    let mut scoped = scope(&rig, wr::Surface::Ask);
    scoped.sandbox = Arc::new(weak);
    drive(
        &rig,
        "s-resolved-weak",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(scoped),
        Arc::default(),
    )
    .await;
    let sandbox = only(&rig, "s-resolved-weak")
        .begin()
        .unwrap()
        .sandbox
        .clone();
    assert!(sandbox.enforcing && sandbox.network, "{sandbox:?}");
}

// ---- AC10 / AC11 -----------------------------------------------------------------------------

#[tokio::test]
async fn no_prompt_tool_output_hook_text_or_credential_reaches_the_record() {
    let rig = rig();
    // The prompt carries the sentinel (see `drive`); hook evidence carries it too.
    let failed = HookOutcome::QualityFailed(HookEvidence {
        stdout: format!("out {SENTINEL}"),
        stderr: format!("err {SENTINEL}"),
        truncated: false,
    });
    std::fs::create_dir_all(rig.workspace.join(format!("dir-{SENTINEL}"))).unwrap();
    let mut with_secret_path = scope(&rig, wr::Surface::Ask);
    let secret_root = rig.workspace.join(format!("dir-{SENTINEL}"));
    let mut session = enforced(&rig.workspace);
    session.scope.writable_roots.push(secret_root);
    with_secret_path.sandbox = Arc::new(session);
    drive(
        &rig,
        "s-secret",
        "priced-model",
        vec![
            answer(&format!("reply {SENTINEL}"), 1, 1),
            answer("again", 1, 1),
        ],
        Some(scripted(vec![failed, HookOutcome::Passed])),
        Some(with_secret_path),
        Arc::default(),
    )
    .await;
    for file in record_files(&rig, "s-secret") {
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains(SENTINEL), "a sentinel reached {file:?}");
        assert!(!text.contains("reply"), "an output reached the record");
    }
    // A record with a hook failure still carries length and digest.
    let record = only(&rig, "s-secret");
    assert!(
        hook_frames(&record)
            .iter()
            .any(|h| h.evidence_len.is_some())
    );
}

#[test]
fn a_secret_in_a_sender_id_made_only_of_permitted_characters_never_reaches_a_frame() {
    let sender = wr::sender_ref(wr::ChannelName::Slack, "U0SECRETSENDER123");
    let frame = serde_json::to_string(&sender).unwrap();
    assert!(!frame.contains("U0SECRETSENDER123") && !frame.contains("SECRET"));
    assert_eq!(sender.sender_len, 17);
    let other = wr::sender_ref(wr::ChannelName::Slack, "U0SECRETSENDER124");
    assert_ne!(sender.sender_sha256, other.sender_sha256);
}

#[test]
fn the_record_schema_is_closed_and_counted() {
    use serde_json::json;
    let line = |body: &wr::Body| -> serde_json::Value {
        let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
        let mut chain = wr::Chain::new(task);
        let bytes = chain.encode(1, body).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    };
    let keys = |v: &serde_json::Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    let common = ["at_ms", "kind", "prev", "seq", "task", "v"];
    let expect = |extra: &[&str]| {
        let mut all: Vec<String> = common.iter().chain(extra).map(|s| s.to_string()).collect();
        all.sort();
        all
    };
    let h32 = wr::H32::new("a".repeat(64)).unwrap();
    let model = wr::ModelRef {
        provider: "p".into(),
        model: "m".into(),
        tier: wr::Tier::Flagship,
    };
    let sandbox = wr::SandboxSnapshot {
        policy: wr::PolicyClass::ReadOnly,
        network: false,
        backend: "b".into(),
        enforcing: true,
        off: false,
        roots: vec![wr::Root {
            kind: wr::RootKind::Device,
            depth: 1,
            sha256: h32.clone(),
        }],
        read_only: vec![],
    };
    let authority = wr::AuthoritySnapshot {
        token: h32.clone(),
        parent_token: None,
        capabilities: 1,
        scope: "s".into(),
        constraint: wr::Constraint {
            allowed: 1,
            max_depth: 1,
            max_subset: 1,
        },
        budget: wr::BudgetAmount {
            requests: 1,
            cost_micros: 1,
        },
        not_after_ms: None,
        uses_limit: None,
        issuer: None,
    };
    let begin = line(&wr::Body::Begin(wr::BeginBody {
        agent: wr::Agent {
            id: "a".into(),
            surface: wr::Surface::Cron,
            parent_task: None,
        },
        model: model.clone(),
        mode: wr::Mode::AutoEdit,
        authority: Some(authority.clone()),
        sandbox: sandbox.clone(),
        hooks: wr::HooksState::Installed,
    }));
    assert_eq!(
        keys(&begin),
        expect(&["agent", "authority", "hooks", "mode", "model", "sandbox"])
    );
    assert_eq!(keys(&begin["agent"]), ["id", "parent_task", "surface"]);
    assert_eq!(keys(&begin["model"]), ["model", "provider", "tier"]);
    assert_eq!(
        keys(&begin["authority"]),
        [
            "budget",
            "capabilities",
            "constraint",
            "issuer",
            "not_after_ms",
            "parent_token",
            "scope",
            "token",
            "uses_limit"
        ]
    );
    assert_eq!(
        keys(&begin["authority"]["constraint"]),
        ["allowed", "max_depth", "max_subset"]
    );
    assert_eq!(
        keys(&begin["authority"]["budget"]),
        ["cost_micros", "requests"]
    );
    assert_eq!(
        keys(&begin["sandbox"]),
        [
            "backend",
            "enforcing",
            "network",
            "off",
            "policy",
            "read_only",
            "roots"
        ]
    );
    assert_eq!(
        keys(&begin["sandbox"]["roots"][0]),
        ["depth", "kind", "sha256"]
    );
    assert_eq!(begin["mode"], json!("auto_edit"));
    assert_eq!(begin["agent"]["surface"], json!("cron"));
    let cases: Vec<(wr::Body, &[&str])> = vec![
        (
            wr::Body::Model(wr::ModelBody {
                model: model.clone(),
                call: 1,
            }),
            &["call", "model"],
        ),
        (
            wr::Body::Authority(wr::AuthorityBody {
                authority: Some(authority),
            }),
            &["authority"],
        ),
        (
            wr::Body::Sandbox(wr::SandboxBody {
                mode: wr::Mode::Plan,
                sandbox,
            }),
            &["mode", "sandbox"],
        ),
        (
            wr::Body::Decision(wr::DecisionBody {
                tool: "Bash".into(),
                risk: wr::Risk::Elevated,
                outcome: wr::DecisionOutcome::Once,
                source: wr::DecisionSource::Channel,
                channel: Some(wr::sender_ref(wr::ChannelName::Telegram, "1")),
            }),
            &["channel", "outcome", "risk", "source", "tool"],
        ),
        (
            wr::Body::Hook(wr::HookBody {
                phase: wr::HookPhaseName::OnStop,
                outcome: wr::HookOutcomeName::Passed,
                detail: None,
                call: None,
                evidence_len: None,
                evidence_sha256: None,
                truncated: false,
                repair: false,
            }),
            &[
                "call",
                "detail",
                "evidence_len",
                "evidence_sha256",
                "outcome",
                "phase",
                "repair",
                "truncated",
            ],
        ),
        (
            wr::Body::Cost(wr::CostBody {
                call: 0,
                provider: "p".into(),
                model: "m".into(),
                tokens: wr::CostTokens {
                    input: 1,
                    output: 2,
                    parent_ctx: 3,
                    cache_creation: None,
                    cache_read: None,
                    reasoning: None,
                },
                provenance: wr::Provenance::Unmarked,
                priced: false,
                cost_micros: None,
                child: Some(wr::ChildRef {
                    id: "c".into(),
                    operation: 1,
                }),
            }),
            &[
                "call",
                "child",
                "cost_micros",
                "model",
                "priced",
                "provenance",
                "provider",
                "tokens",
            ],
        ),
        (
            wr::Body::Child(wr::ChildBody {
                child_id: "c".into(),
                token: h32.clone(),
                outcome: wr::ChildOutcome::Failed,
                tokens: wr::ChildTokens {
                    input: 1,
                    output: 2,
                },
                priced: false,
                cost_micros: None,
            }),
            &[
                "child_id",
                "cost_micros",
                "outcome",
                "priced",
                "token",
                "tokens",
            ],
        ),
        (
            wr::Body::End(wr::EndBody {
                outcome: wr::EndOutcome::MaxTurns,
                complete: false,
                gaps: vec![
                    wr::Gap::AuxCall,
                    wr::Gap::InterruptedCall,
                    wr::Gap::UnattributedRows,
                    wr::Gap::WriteFailed,
                    wr::Gap::Capped,
                ],
                totals: wr::Totals::default(),
                authority: Some(wr::AuthorityTotals::default()),
            }),
            &["authority", "complete", "gaps", "outcome", "totals"],
        ),
        (
            wr::Body::Seal(wr::SealBody {
                alg: "sha256".into(),
                head: h32,
                signature: None,
                signer: None,
            }),
            &["alg", "head", "signature", "signer"],
        ),
    ];
    for (body, extra) in &cases {
        let value = line(body);
        assert_eq!(keys(&value), expect(extra), "{}", body.kind());
        assert_eq!(value["kind"], json!(body.kind()));
    }
    let end = line(&cases[7].0);
    assert_eq!(
        keys(&end["totals"]),
        [
            "calls",
            "cost_micros",
            "tokens_in",
            "tokens_out",
            "unpriced_calls"
        ]
    );
    assert_eq!(keys(&end["authority"]), ["consumed", "refunded", "revoked"]);
    assert_eq!(
        end["gaps"],
        json!([
            "aux_call",
            "interrupted_call",
            "unattributed_rows",
            "write_failed",
            "capped"
        ])
    );
    // Every enum value is named exactly as the ADR table.
    assert_eq!(
        serde_json::to_value(wr::Surface::Subagent).unwrap(),
        json!("subagent")
    );
    assert_eq!(
        serde_json::to_value(wr::Tier::CheapAgentic).unwrap(),
        json!("cheap_agentic")
    );
    assert_eq!(
        serde_json::to_value(wr::RootKind::Toolchain).unwrap(),
        json!("toolchain")
    );
    assert_eq!(
        serde_json::to_value(wr::EndOutcome::Interrupted).unwrap(),
        json!("interrupted")
    );
    // The reader refuses an unknown field, kind and value.
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let mut chain = wr::Chain::new(task.clone());
    let good = chain.encode(1, &cases[0].0).unwrap();
    // A model frame cannot open a record: `begin` first.
    assert!(matches!(
        wr::read(&good),
        Err(wr::ReadError::Corrupt { .. })
    ));
    let mut chain = wr::Chain::new(task);
    let mut bytes = chain
        .encode(
            1,
            &wr::Body::Begin(wr::BeginBody {
                agent: wr::Agent {
                    id: "a".into(),
                    surface: wr::Surface::Ask,
                    parent_task: None,
                },
                model,
                mode: wr::Mode::Normal,
                authority: None,
                sandbox: wr::SandboxSnapshot {
                    policy: wr::PolicyClass::Permissive,
                    network: true,
                    backend: "noop".into(),
                    enforcing: false,
                    off: true,
                    roots: vec![],
                    read_only: vec![],
                },
                hooks: wr::HooksState::NotInstalled,
            }),
        )
        .unwrap();
    assert!(wr::read(&bytes).is_ok());
    let text = String::from_utf8(bytes.clone()).unwrap();
    for bad in [
        text.replace("\"hooks\"", "\"hooks_extra\":1,\"hooks\""),
        text.replace("\"not_installed\"", "\"sometimes\""),
        text.replace("\"kind\":\"begin\"", "\"kind\":\"mystery\""),
    ] {
        assert!(
            matches!(wr::read(bad.as_bytes()), Err(wr::ReadError::Corrupt { .. })),
            "{bad}"
        );
    }
    bytes.clear();
}

#[test]
fn a_newer_version_is_unsupported() {
    let line = b"{\"v\":2,\"seq\":0,\"task\":\"0123456789abcdef0123456789abcdef\",\"at_ms\":1,\"kind\":\"begin\",\"prev\":\"0000000000000000000000000000000000000000000000000000000000000000\"}\n";
    assert_eq!(wr::read(line), Err(wr::ReadError::Unsupported(2)));
}

fn finished_record(rig: &Rig, session: &str) -> (PathBuf, Vec<u8>) {
    let file = record_files(rig, session).remove(0);
    let bytes = std::fs::read(&file).unwrap();
    (file, bytes)
}

#[tokio::test]
async fn an_edited_frame_breaks_the_chain() {
    let rig = rig();
    drive(
        &rig,
        "s-edit",
        "priced-model",
        vec![answer("x", 4, 3)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let (_, bytes) = finished_record(&rig, "s-edit");
    let text = String::from_utf8(bytes).unwrap();
    // Edit a middle frame (the cost frame) in place.
    let edited = text.replacen("\"in\":4", "\"in\":5", 1);
    assert_ne!(edited, text);
    assert!(matches!(
        wr::read(edited.as_bytes()),
        Err(wr::ReadError::ChainBroken { .. })
    ));
}

#[tokio::test]
async fn a_truncated_tail_is_open_and_not_claimed_detected() {
    let rig = rig();
    drive(
        &rig,
        "s-trunc",
        "priced-model",
        vec![answer("x", 4, 3)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let (_, bytes) = finished_record(&rig, "s-trunc");
    // Cut the last whole frame (`end`) off cleanly: the chain still verifies, and the record
    // reads as open. This is NOT detected (DF-18-2-AUTHENTICATED-JOURNAL owns that).
    let cut = bytes[..bytes.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    let record = wr::read(&bytes[..cut]).expect("the chain of what remains is intact");
    assert_eq!(record.status, wr::Status::Open);
    assert!(
        !record.torn_tail,
        "a clean cut is not even reported as torn"
    );
}

#[tokio::test]
async fn a_torn_tail_is_reported_and_earlier_frames_survive() {
    let rig = rig();
    drive(
        &rig,
        "s-torn",
        "priced-model",
        vec![answer("x", 4, 3)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    let (_, bytes) = finished_record(&rig, "s-torn");
    let complete = wr::read(&bytes).unwrap();
    let cut = bytes[..bytes.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    let mut torn = bytes[..cut].to_vec();
    torn.extend_from_slice(b"{\"v\":1,\"seq\":9,\"ta");
    let record = wr::read(&torn).unwrap();
    assert!(record.torn_tail);
    assert_eq!(
        record.frames.len(),
        complete.frames.len() - 1,
        "earlier frames survive"
    );
    assert_eq!(record.status, wr::Status::Open);
}

#[test]
fn a_present_signature_is_never_reported_verified() {
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let mut chain = wr::Chain::new(task);
    let begin = wr::Body::Begin(wr::BeginBody {
        agent: wr::Agent {
            id: "a".into(),
            surface: wr::Surface::Ask,
            parent_task: None,
        },
        model: wr::ModelRef {
            provider: "p".into(),
            model: "m".into(),
            tier: wr::Tier::Flagship,
        },
        mode: wr::Mode::Normal,
        authority: None,
        sandbox: wr::SandboxSnapshot {
            policy: wr::PolicyClass::Permissive,
            network: true,
            backend: "noop".into(),
            enforcing: false,
            off: true,
            roots: vec![],
            read_only: vec![],
        },
        hooks: wr::HooksState::NotInstalled,
    });
    let mut bytes = chain.encode(1, &begin).unwrap();
    bytes.extend(
        chain
            .encode(
                2,
                &wr::Body::End(wr::EndBody {
                    outcome: wr::EndOutcome::Completed,
                    complete: true,
                    gaps: vec![],
                    totals: wr::Totals::default(),
                    authority: None,
                }),
            )
            .unwrap(),
    );
    bytes.extend(
        chain
            .encode(
                3,
                &wr::Body::Seal(wr::SealBody {
                    alg: "sha256".into(),
                    head: wr::H32::new("b".repeat(64)).unwrap(),
                    signature: Some("ab".repeat(32)),
                    signer: Some("someone".into()),
                }),
            )
            .unwrap(),
    );
    let record = wr::read(&bytes).unwrap();
    assert!(
        record.signature_present,
        "reported as signed by a later version, unchecked"
    );
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
}

// ---- AC13 ------------------------------------------------------------------------------------

#[tokio::test]
async fn deleting_the_session_removes_its_records_and_a_missing_directory_reads_none_recorded() {
    let rig = rig();
    drive(
        &rig,
        "s-del",
        "priced-model",
        vec![answer("x", 1, 1)],
        None,
        Some(scope(&rig, wr::Surface::Ask)),
        Arc::default(),
    )
    .await;
    assert_eq!(records(&rig, "s-del").len(), 1);
    use rustain::domain::ports::StoragePort;
    rig.storage.delete_conversation("s-del").await.unwrap();
    assert!(record_files(&rig, "s-del").is_empty());
    assert!(
        rig.storage
            .list_work_records("s-del")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        rig.storage
            .list_work_records("never-existed")
            .await
            .unwrap()
            .is_none()
    );
}

// ---- AC3: delegated authority ----------------------------------------------------------------

mod authority {
    use super::*;
    use rustain::domain::clock::SystemClock;
    use rustain::domain::models::{AgentId, Budget, CapabilityToken};
    use rustain::domain::ports::ChildSettlement;
    use rustain::domain::services::authority_ledger::AuthorityLedger;
    use rustain::infrastructure::runtime::work_record::AuthorityBinding;

    fn fixture() -> (Arc<AuthorityLedger>, CapabilityToken, CapabilityToken) {
        let root = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            Arc::new(SystemClock::default()),
        ));
        let child = ledger
            .delegate(&root, CapabilityToken::r1_child_request(AgentId::new()))
            .expect("a narrower child grant");
        (ledger, root, child)
    }

    fn bound(rig: &Rig, ledger: &Arc<AuthorityLedger>, token: &CapabilityToken) -> WorkScope {
        let mut scope = scope(rig, wr::Surface::Subagent);
        scope.authority = Some(AuthorityBinding {
            ledger: ledger.clone(),
            token: token.clone(),
        });
        scope
    }

    #[tokio::test]
    async fn authority_snapshot_matches_the_ledger_token_in_every_grant_field() {
        let rig = rig();
        let (ledger, root, child) = fixture();
        // A delegated child fixture: parent id and constraint are non-null.
        let recorder = begun_in(&rig, "s-auth", "priced-model", bound(&rig, &ledger, &child)).await;
        recorder.finish(false, "s", &Rows::default()).await;
        let snapshot = only(&rig, "s-auth")
            .begin()
            .unwrap()
            .authority
            .clone()
            .expect("a bound token");
        assert_eq!(snapshot.token.as_str(), hex::encode(child.id.0));
        assert_eq!(
            snapshot
                .parent_token
                .as_ref()
                .map(|p| p.as_str().to_owned()),
            Some(hex::encode(root.id.0))
        );
        assert_eq!(snapshot.capabilities, child.capabilities.0);
        assert_eq!(snapshot.scope, child.scope.as_str());
        assert_eq!(snapshot.constraint.allowed, child.constraint.allowed.0);
        assert_eq!(
            snapshot.constraint.max_depth as usize,
            child.constraint.max_depth
        );
        assert_eq!(
            snapshot.constraint.max_subset,
            child.constraint.max_subset.0
        );
        assert_eq!(snapshot.budget.requests, child.budget.requests);
        assert_eq!(snapshot.budget.cost_micros, child.budget.cost_micros);
        assert_eq!(snapshot.not_after_ms, child.not_after);
        assert_eq!(snapshot.uses_limit, child.uses_limit);
        assert_eq!(snapshot.issuer, None);
        assert!(snapshot.capabilities != 0 && snapshot.constraint.allowed != 0);
        // The root fixture proves the null forms.
        let rig = self::rig();
        let recorder = begun_in(&rig, "s-root", "priced-model", bound(&rig, &ledger, &root)).await;
        recorder.finish(false, "s", &Rows::default()).await;
        let root_snapshot = only(&rig, "s-root")
            .begin()
            .unwrap()
            .authority
            .clone()
            .unwrap();
        assert!(root_snapshot.parent_token.is_none() && root_snapshot.issuer.is_none());
        // A task under no token records `null`, never an invented grant.
        let rig = self::rig();
        let recorder = begun(&rig, "s-none", "priced-model").await;
        recorder.finish(false, "s", &Rows::default()).await;
        assert!(only(&rig, "s-none").begin().unwrap().authority.is_none());
        assert!(only(&rig, "s-none").end().unwrap().authority.is_none());
    }

    #[tokio::test]
    async fn two_issuers_give_different_records() {
        use ed25519_dalek::SigningKey;
        use rustain::domain::models::peer_identity::PeerId;
        let (ledger, root, _) = fixture();
        let mut issuers = Vec::new();
        for seed in [1u8, 2u8] {
            let key = SigningKey::from_bytes(&[seed; 32]);
            let peer = PeerId::from_public_key(&key.verifying_key().to_bytes()).unwrap();
            let token = ledger
                .delegate_signed(
                    &root,
                    CapabilityToken::r1_child_request(AgentId::new()),
                    &key,
                    peer,
                )
                .unwrap();
            let rig = rig();
            let recorder = begun_in(
                &rig,
                "s-issuer",
                "priced-model",
                bound(&rig, &ledger, &token),
            )
            .await;
            recorder.finish(false, "s", &Rows::default()).await;
            let snapshot = only(&rig, "s-issuer")
                .begin()
                .unwrap()
                .authority
                .clone()
                .unwrap();
            issuers.push(snapshot.issuer.expect("a signed grant names its issuer"));
        }
        assert_ne!(issuers[0], issuers[1], "two issuers give different records");
        assert!(issuers.iter().all(|i| i.as_str().len() == 64));
    }

    #[tokio::test]
    async fn consumption_lands_in_end_not_begin() {
        let rig = rig();
        let (ledger, _root, child) = fixture();
        let recorder = begun_in(&rig, "s-use", "priced-model", bound(&rig, &ledger, &child)).await;
        ledger
            .consume(
                &child.id,
                Budget {
                    requests: 1,
                    cost_micros: 5,
                },
            )
            .unwrap();
        recorder.finish(false, "s", &Rows::default()).await;
        let record = only(&rig, "s-use");
        let grant = record.begin().unwrap().authority.clone().unwrap();
        assert_eq!(
            (grant.budget.requests, grant.budget.cost_micros),
            (child.budget.requests, child.budget.cost_micros),
            "begin holds the immutable grant, never the consumption"
        );
        let totals = record.end().unwrap().authority.unwrap();
        assert_eq!(
            (totals.consumed.requests, totals.consumed.cost_micros),
            (1, 5)
        );
        assert!(!totals.revoked);
    }

    #[tokio::test]
    async fn a_revoked_token_is_recorded_revoked() {
        let rig = rig();
        let (ledger, _root, child) = fixture();
        let recorder = begun_in(&rig, "s-rev", "priced-model", bound(&rig, &ledger, &child)).await;
        ledger.revoke(&child.id).unwrap();
        recorder.finish(true, "s", &Rows::default()).await;
        assert!(
            only(&rig, "s-rev")
                .end()
                .unwrap()
                .authority
                .unwrap()
                .revoked
        );
    }

    #[tokio::test]
    async fn a_settled_child_links_to_its_parent_task() {
        let rig = rig();
        let (ledger, root, child) = fixture();
        let recorder = begun_in(&rig, "s-child", "priced-model", bound(&rig, &ledger, &root)).await;
        assert!(
            child.is_subset_of(&root),
            "the child's grant is a subset of the parent's"
        );
        rustain::domain::ports::settle_child(
            &root.id,
            ChildSettlement {
                child_id: "child-1".into(),
                token: child.id,
                outcome: wr::ChildOutcome::Completed,
                model: "priced-model".into(),
                usage: TokenUsage {
                    tokens_in: 100,
                    tokens_out: 50,
                    parent_ctx: 0,
                    cache_creation_tokens: Some(1),
                    cache_read_tokens: Some(2),
                    reasoning_tokens: Some(1),
                },
            },
        );
        recorder.finish(false, "s", &Rows::default()).await;
        let record = only(&rig, "s-child");
        let child_frame = record
            .frames
            .iter()
            .find_map(|f| match &f.body {
                wr::Body::Child(c) => Some(c),
                _ => None,
            })
            .expect("a settled child appears as a `child` frame");
        assert_eq!(child_frame.child_id, "child-1");
        assert_eq!(child_frame.token.as_str(), hex::encode(child.id.0));
        assert_eq!(child_frame.outcome, wr::ChildOutcome::Completed);
        assert_eq!(
            (child_frame.tokens.input, child_frame.tokens.output),
            (100, 50)
        );
        // Priced with a ledger row's arithmetic: cache and reasoning counted.
        let expected = rustain::domain::services::cost_calculator::cost_for_model_usage(
            "priced-model",
            &TokenUsage {
                tokens_in: 100,
                tokens_out: 50,
                parent_ctx: 0,
                cache_creation_tokens: Some(1),
                cache_read_tokens: Some(2),
                reasoning_tokens: Some(1),
            },
            &pricing(),
        )
        .and_then(wr::micros_from_usd);
        assert_eq!(child_frame.cost_micros, expected);
        assert!(child_frame.priced);
        // A child settling after the task ended links to nothing.
        rustain::domain::ports::settle_child(
            &root.id,
            ChildSettlement {
                child_id: "late".into(),
                token: child.id,
                outcome: wr::ChildOutcome::Failed,
                model: "priced-model".into(),
                usage: TokenUsage {
                    tokens_in: 1,
                    tokens_out: 1,
                    parent_ctx: 0,
                    cache_creation_tokens: None,
                    cache_read_tokens: None,
                    reasoning_tokens: None,
                },
            },
        );
        assert_eq!(only(&rig, "s-child").frames.len(), record.frames.len());
    }

    #[test]
    fn child_cost_prices_cache_and_reasoning_like_a_ledger_row() {
        use rustain::domain::services::cost_calculator::{cost_for_entry, cost_for_model_usage};
        let usage = TokenUsage {
            tokens_in: 1_000,
            tokens_out: 500,
            parent_ctx: 0,
            cache_creation_tokens: Some(200),
            cache_read_tokens: Some(300),
            reasoning_tokens: Some(100),
        };
        let entry = UsageLedgerEntry {
            timestamp_ms: 0,
            session_id: "s".into(),
            conversation_id: "s".into(),
            provider_id: "replies".into(),
            model: "priced-model".into(),
            tier: ModelTier::CheapAgentic,
            step_kind: None,
            escalation_reason: EscalationReason::None,
            usage: usage.clone(),
            provenance: None,
            child: None,
        };
        let from_row = cost_for_entry(&entry, &pricing()).unwrap();
        let from_child = cost_for_model_usage("priced-model", &usage, &pricing()).unwrap();
        assert_eq!(from_row, from_child, "the same arithmetic as a ledger row");
        let without = cost_for_model_usage(
            "priced-model",
            &TokenUsage {
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
                ..usage
            },
            &pricing(),
        )
        .unwrap();
        assert!(
            from_child > without,
            "cache and reasoning tokens are counted"
        );
    }
}

// ---- patch round 1 witnesses -----------------------------------------------------------------

/// A ledger whose read always fails.
struct Unreadable;

#[async_trait]
impl UsageLedgerPort for Unreadable {
    async fn append(&self, _: UsageLedgerEntry) -> Result<(), StorageError> {
        Ok(())
    }
    async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Err(StorageError::IoError("unreadable".into()))
    }
    async fn read_since(
        &self,
        _: i64,
        _: LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Err(StorageError::IoError("unreadable".into()))
    }
}

#[tokio::test]
async fn an_mcp_tool_name_is_recorded_as_a_digest_never_verbatim() {
    use rustain::domain::models::{ApprovalOutcome, PermissionResolution, ToolRisk};
    use rustain::domain::ports::WorkEvents;
    let rig = rig();
    let recorder = begun(&rig, "s-tool", "priced-model").await;
    let hostile = format!("mcp__server-{SENTINEL}__tool");
    recorder.decision(
        &hostile,
        ToolRisk::Elevated,
        &ApprovalOutcome::Reject { feedback: None },
        PermissionResolution::Operator,
        None,
    );
    recorder.decision(
        "Bash",
        ToolRisk::Elevated,
        &ApprovalOutcome::Once,
        PermissionResolution::Policy,
        None,
    );
    recorder.finish(false, "s", &Rows::default()).await;
    let text = std::fs::read_to_string(&record_files(&rig, "s-tool")[0]).unwrap();
    assert!(
        !text.contains(SENTINEL),
        "server-supplied bytes reached the record"
    );
    let tools: Vec<String> = only(&rig, "s-tool")
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Decision(d) => Some(d.tool.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 2, "both decisions are persisted frames");
    assert!(tools[0].len() <= 64, "within the v1 bound: {}", tools[0]);
    assert!(
        tools[0].starts_with("ext:") && tools[1] == "Bash",
        "{tools:?}"
    );
}

#[tokio::test]
async fn totals_equal_the_sum_of_the_durable_cost_frames() {
    use rustain::domain::models::PermissionMode::Normal;
    let rig = rig();
    let recorder = begun(&rig, "s-totals", "priced-model").await;
    let ledger = Rows::default();
    // More calls than a record can hold: the refused cost frames must not be in the totals.
    for _ in 0..300 {
        let entry = row("priced-model", "replies", 1);
        recorder.call_admitted(Normal);
        recorder.claim_row(&entry);
        ledger.append(entry.clone()).await.unwrap();
        recorder.call_settled(&entry, true);
    }
    recorder.finish(false, "s", &ledger).await;
    let record = only(&rig, "s-totals");
    let end = record.end().unwrap();
    assert!(end.gaps.contains(&wr::Gap::Capped));
    assert!((costs(&record).len() as u32) < 300);
    assert_eq!(end.totals.calls as usize, costs(&record).len());
    assert_eq!(
        end.totals.tokens_in,
        costs(&record)
            .iter()
            .map(|c| u64::from(c.tokens.input))
            .sum::<u64>()
    );
}

#[tokio::test]
async fn an_unreadable_ledger_and_duplicate_rows_are_named_gaps() {
    use rustain::domain::models::PermissionMode::Normal;
    let rig = rig();
    let recorder = begun(&rig, "s-unread", "priced-model").await;
    recorder.finish(false, "s", &Unreadable).await;
    let end = only(&rig, "s-unread").end().unwrap().clone();
    assert!(end.gaps.contains(&wr::Gap::UnattributedRows) && !end.complete);
    // Two identical rows, one claim: the second is nobody's.
    let recorder = begun(&rig, "s-dup", "priced-model").await;
    let entry = row("priced-model", "replies", 5);
    let ledger = Rows::default();
    recorder.call_admitted(Normal);
    recorder.claim_row(&entry);
    ledger.append(entry.clone()).await.unwrap();
    ledger.append(entry.clone()).await.unwrap();
    recorder.call_settled(&entry, true);
    recorder.finish(false, "s", &ledger).await;
    assert!(
        only(&rig, "s-dup")
            .end()
            .unwrap()
            .gaps
            .contains(&wr::Gap::UnattributedRows)
    );
}

#[test]
fn a_malformed_seal_is_corrupt() {
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    for (alg, signature) in [("md5", None), ("sha256", Some("not hex"))] {
        let mut chain = wr::Chain::new(task.clone());
        let begin = wr::Body::Begin(wr::BeginBody {
            agent: wr::Agent {
                id: "a".into(),
                surface: wr::Surface::Ask,
                parent_task: None,
            },
            model: wr::ModelRef {
                provider: "p".into(),
                model: "m".into(),
                tier: wr::Tier::Flagship,
            },
            mode: wr::Mode::Normal,
            authority: None,
            sandbox: wr::SandboxSnapshot {
                policy: wr::PolicyClass::Permissive,
                network: true,
                backend: "noop".into(),
                enforcing: false,
                off: true,
                roots: vec![],
                read_only: vec![],
            },
            hooks: wr::HooksState::NotInstalled,
        });
        let mut bytes = chain.encode(1, &begin).unwrap();
        bytes.extend(
            chain
                .encode(
                    2,
                    &wr::Body::Seal(wr::SealBody {
                        alg: alg.into(),
                        head: wr::H32::new("b".repeat(64)).unwrap(),
                        signature: signature.map(str::to_owned),
                        signer: None,
                    }),
                )
                .unwrap(),
        );
        assert!(
            matches!(wr::read(&bytes), Err(wr::ReadError::Corrupt { .. })),
            "{alg} {signature:?}"
        );
    }
}

// ---- the reader enforces its bounds while it iterates -----------------------------------------

fn hand_begin(task: &wr::H16) -> (wr::Chain, Vec<u8>) {
    let mut chain = wr::Chain::new(task.clone());
    let line = chain
        .encode(
            1,
            &wr::Body::Begin(wr::BeginBody {
                agent: wr::Agent {
                    id: "a".into(),
                    surface: wr::Surface::Ask,
                    parent_task: None,
                },
                model: wr::ModelRef {
                    provider: "p".into(),
                    model: "m".into(),
                    tier: wr::Tier::Flagship,
                },
                mode: wr::Mode::Normal,
                authority: None,
                sandbox: wr::SandboxSnapshot {
                    policy: wr::PolicyClass::Permissive,
                    network: true,
                    backend: "noop".into(),
                    enforcing: false,
                    off: true,
                    roots: vec![],
                    read_only: vec![],
                },
                hooks: wr::HooksState::NotInstalled,
            }),
        )
        .unwrap();
    (chain, line)
}

#[test]
fn a_line_over_the_frame_limit_is_refused_at_that_line() {
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let (_, mut bytes) = hand_begin(&task);
    bytes.extend(std::iter::repeat_n(b'x', wr::FRAME_MAX_BYTES));
    bytes.push(b'\n');
    match wr::read(&bytes) {
        Err(wr::ReadError::Corrupt { line: 2, reason }) => {
            assert!(reason.contains("byte limit"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn more_frames_than_a_task_may_have_are_refused_at_the_first_excess() {
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let (mut chain, mut bytes) = hand_begin(&task);
    // 256 frames are the bound: the 257th line is refused, whatever it holds.
    for call in 1..wr::TASK_MAX_FRAMES {
        let body = wr::Body::Model(wr::ModelBody {
            model: wr::ModelRef {
                provider: "p".into(),
                model: "m".into(),
                tier: wr::Tier::Flagship,
            },
            call,
        });
        bytes.extend(chain.encode(2, &body).unwrap());
    }
    assert_eq!(
        wr::read(&bytes).unwrap().frames.len(),
        wr::TASK_MAX_FRAMES as usize
    );
    bytes.extend_from_slice(b"{}\n");
    match wr::read(&bytes) {
        Err(wr::ReadError::Corrupt { line, reason }) => {
            assert_eq!(line, wr::TASK_MAX_FRAMES as usize + 1);
            assert!(reason.contains("frames a task may have"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// A newline-heavy file at the session cap is refused at its first bad line without indexing the
/// other sixteen million: the work is bounded by the limits, not by the file.
#[test]
fn a_newline_heavy_file_near_the_cap_is_refused_cheaply() {
    let task = wr::H16::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let (_, mut bytes) = hand_begin(&task);
    bytes.resize(wr::SESSION_MAX_BYTES as usize, b'\n');
    let started = std::time::Instant::now();
    let refused = wr::read(&bytes);
    let took = started.elapsed();
    assert!(
        matches!(refused, Err(wr::ReadError::Corrupt { line: 2, .. })),
        "{refused:?}"
    );
    assert!(
        took < std::time::Duration::from_millis(100),
        "refusing it took {took:?}: the reader walked the whole file"
    );
}

/// H2: a mode that asks for no network is recorded as open when the backend cannot restrict
/// TCP (Landlock ABI < 4 installs no network rule), and as closed when it can.
#[test]
fn a_network_restriction_the_abi_cannot_enforce_is_not_recorded_as_closed() {
    use rustain::domain::models::PermissionMode;
    let workspace = std::path::Path::new("/w");
    let ctx = wr::RootContext {
        workspace,
        temp: std::path::Path::new("/tmp"),
    };
    let with_abi = |abi: u32| {
        let mut session = enforced(workspace);
        session.scope.network = true;
        if let SandboxStatus::Enforced {
            abi: a,
            network_enforced,
            ..
        } = &mut session.status
        {
            *a = abi;
            // The resolver reports `true` whenever the configuration did not ask to close it.
            *network_enforced = true;
        }
        wr::SandboxSnapshot::of(&session, PermissionMode::Plan, &ctx)
    };
    assert!(with_abi(3).network, "ABI 3 cannot close the network");
    assert!(!with_abi(6).network, "ABI 6 closes it in Plan mode");
}

/// B2: inferred finals (a stream that disconnects, the tool-iteration cap) are held like the
/// provider's own: the observer reads `end` at the moment it receives the terminal.
async fn inferred_final_sees_end(
    session: &str,
    replies: Vec<Vec<StreamChunk>>,
) -> Vec<&'static str> {
    let rig = rig();
    let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let observed = Arc::clone(&seen);
    let (sessions, name) = (rig.sessions.clone(), session.to_owned());
    drive_observed(
        &rig,
        session,
        "priced-model",
        replies,
        Some(Arc::new(SlowStop { gated: false })),
        Some(scope(&rig, wr::Surface::Daemon)),
        Arc::default(),
        move |event| {
            if matches!(
                event,
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::TurnComplete { .. },
                    ..
                }
            ) {
                let dir = sessions.join(&name).join("work-record");
                let last = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                    .filter_map(|p| wr::read(&std::fs::read(p).unwrap()).ok())
                    .filter_map(|r| r.frames.last().map(|f| f.body.kind()))
                    .next()
                    .unwrap_or("none");
                observed.lock().unwrap().push(last);
            }
        },
    )
    .await;
    std::mem::take(&mut *seen.lock().unwrap())
}

#[tokio::test]
async fn a_stream_disconnect_final_is_published_only_after_end() {
    // The stream ends without a terminal record: the runtime infers a cancelled completion.
    let text = StreamChunk::Text {
        content: "cut off".into(),
        parent_tool_use_id: None,
    };
    assert_eq!(
        inferred_final_sees_end("s-disconnect", vec![vec![text]]).await,
        vec!["end"]
    );
}

#[tokio::test]
async fn the_iteration_cap_final_is_published_only_after_end() {
    // Every reply asks for a tool, so the loop runs into its cap and infers a final.
    let replies = (0..300)
        .map(|n| {
            vec![
                StreamChunk::ToolUse {
                    id: format!("t{n}"),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ]
        })
        .collect();
    let seen = inferred_final_sees_end("s-cap", replies).await;
    assert_eq!(seen.last(), Some(&"end"), "{seen:?}");
}

/// B3: a provider's own non-explicit cancellation completion (the Responses transport emits it)
/// is a final too and waits for `end`.
#[tokio::test]
async fn a_provider_cancellation_final_is_published_only_after_end() {
    let replies = vec![vec![
        StreamChunk::Text {
            content: "partial".into(),
            parent_tool_use_id: None,
        },
        StreamChunk::TurnComplete {
            stop_reason: StopReason::Cancelled,
            explicit_terminal: false,
        },
    ]];
    assert_eq!(
        inferred_final_sees_end("s-provider-cancel", replies).await,
        vec!["end"]
    );
}

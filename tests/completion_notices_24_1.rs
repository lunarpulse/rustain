//! FR191 D-58 — scheduled-job completion notices through the real daemon.
//!
//! The production producer (`CronSchedulerAdapter`, started through
//! `SchedulerPort::start_loop`, running a real `DaemonCore` turn over a scripted
//! provider) feeds its `CronCompletion` channel into the production
//! `AttachServer::run` on a Unix socket. A TrustedLocal attachment must receive
//! exactly one status-only `SystemNotice` per job; a Peer attachment must receive
//! none. Absence is proven against a bus witness both tiers receive, never by
//! sleeping. The scheduler runs on the real clock with a six-field schedule that
//! is due once, a few seconds from now; the deadline is only a hang guard.

#![cfg(all(feature = "cron", unix))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::StreamExt;
use futures::stream::BoxStream;
use rustain::adapters::daemon::protocol::{
    AttachMode, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
};
use rustain::adapters::daemon::runtime::{DaemonCore, DaemonTurnRuntime};
use rustain::adapters::daemon::server::AttachServer;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{
    NoOpApprovalPersistence, NoOpChannel, NoOpContext, NoOpMemory, NoOpPersona, NoOpSecurity,
    NoOpToolSet, NoOpUsageLedger,
};
use rustain::adapters::rap::AgentSigner;
use rustain::adapters::scheduler::cron::{
    CronCompletion, CronOutcome, CronSchedulerAdapter, ScheduledJob,
};
use rustain::domain::errors::ProviderError;
use rustain::domain::events::AppEvent;
use rustain::domain::models::provider::ModelDescriptor;
use rustain::domain::models::{
    AppConfig, CompletionOptions, Conversation, Message, MessageRole, NoticeLevel, StopReason,
    StreamChunk,
};
use rustain::domain::ports::{
    ChannelPort, ContextPort, SchedulerPort, SecurityPort, StoragePort, StreamingProvider,
    ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::infrastructure::paths::sessions_dir;
use rustain::infrastructure::runtime::event_bus::{RawEvent, RawEventKind};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Hang guard only (real time).
const DEADLINE: Duration = Duration::from_secs(30);
const WITNESS: &str = "FR191-COMPLETION-WITNESS";
const REPLY_CANARY: &str = "REPLY-CANARY-7731";
const ERROR_CANARY: &str = "PROVIDER-ERROR-CANARY-4408";
const PROMPT_CANARY: &str = "PROMPT-CANARY-9120";

/// `ok` prompts answer, `boom` prompts fail the provider call, `long` prompts
/// stop at the output limit.
struct JobProvider(Arc<Hold>);

/// Barrier for the `hold` prompt: the provider announces it is mid-stream, then
/// waits for the test's release. Both are `Notify` permits, so neither side can
/// miss the other.
#[derive(Default)]
struct Hold {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

/// Records every `notify_completion` the daemon sends to its composed channel.
struct SpyChannel(mpsc::UnboundedSender<(String, Option<String>)>);

#[async_trait::async_trait]
impl ChannelPort for SpyChannel {
    async fn notify_completion(
        &self,
        summary: &str,
        scheduled_reply: Option<&str>,
    ) -> Result<(), rustain::domain::errors::TransitionError> {
        let _ = self
            .0
            .send((summary.to_owned(), scheduled_reply.map(str::to_owned)));
        Ok(())
    }
}

#[async_trait::async_trait]
impl StreamingProvider for JobProvider {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        let prompt = messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::User)
            .map(|m| m.content.clone())
            .unwrap_or_default();
        if prompt.contains("hold") {
            self.0.entered.notify_one();
            self.0.release.notified().await;
        }
        if prompt.contains("boom") {
            return Err(ProviderError::Other(ERROR_CANARY.into()));
        }
        let stop_reason = if prompt.contains("long") {
            StopReason::MaxTokens
        } else {
            StopReason::EndTurn
        };
        let mut chunks = vec![
            StreamChunk::Text {
                content: REPLY_CANARY.into(),
                parent_tool_use_id: None,
            },
            StreamChunk::provider_terminal(stop_reason),
        ];
        if prompt.contains("twice") {
            chunks.push(StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            });
        }
        Ok(futures::stream::iter(chunks).boxed())
    }
    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "fr191-cron".into()
    }
    fn list_models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

fn build_runtime(
    storage: Arc<dyn StoragePort>,
    workspace: &Path,
    hold: Arc<Hold>,
) -> Arc<DaemonTurnRuntime> {
    let security: Arc<dyn SecurityPort> = Arc::new(NoOpSecurity);
    let tools: Arc<dyn ToolSetPort> = Arc::new(NoOpToolSet);
    let approval = ApprovalRuntime::new(64, Arc::new(NoOpApprovalPersistence));
    let tool_scheduler = rustain::domain::services::tool_scheduler::ToolScheduler::new(
        security.clone(),
        tools.clone(),
        approval.clone(),
        64,
    );
    Arc::new(DaemonTurnRuntime {
        hooks: None,
        recipient_context: Arc::new(Default::default()),
        provider: Arc::new(JobProvider(hold)),
        app_config: Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        security,
        tools,
        tool_scheduler,
        persona: Arc::new(NoOpPersona),
        context_assembler: Arc::new(ArcSwap::from_pointee(None)),
        context: Arc::new(ArcSwap::from_pointee(
            Arc::new(NoOpContext) as Arc<dyn ContextPort>
        )),
        storage: storage.clone(),
        fs_storage: Arc::new(FileSystemStorage::with_workspace_root(
            sessions_dir(workspace),
            workspace.to_path_buf(),
        )),
        usage_ledger: Arc::new(NoOpUsageLedger),
        daily: None,
        telemetry: rustain::infrastructure::telemetry::ActiveRatioWindow::new_in_memory(),
        plan_injector: Arc::new(
            rustain::domain::services::plan_mode_injector::DefaultPlanInjector::new(),
        ),
        approval,
        workspace: workspace.to_path_buf(),
        #[cfg(feature = "mcp")]
        mcp_task_runtimes: Vec::new(),
    })
}

async fn next_frame(stream: &mut UnixStream) -> DaemonFrame {
    tokio::time::timeout(DEADLINE, read_frame::<_, DaemonFrame>(stream))
        .await
        .expect("frame deadline")
        .expect("decode daemon frame")
        .expect("connection open")
}

async fn attach(path: &Path, tier: ConnectionTier, seed: u8) -> UnixStream {
    let mut stream = UnixStream::connect(path).await.expect("connect daemon");
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]));
    {
        let (mut read, mut write) = stream.split();
        answer_attach_challenge(&mut read, &mut write, true, tier, &signer)
            .await
            .expect("signed attach");
    }
    match next_frame(&mut stream).await {
        DaemonFrame::AttachAck { granted_mode, .. } => {
            assert_eq!(granted_mode, AttachMode::ReadOnly)
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

fn notice_of(frame: &DaemonFrame) -> Option<(NoticeLevel, String)> {
    match frame {
        DaemonFrame::Event(RawEvent {
            kind: RawEventKind::SystemNotice { level, message },
            ..
        }) => Some((*level, message.clone())),
        _ => None,
    }
}

/// Every SystemNotice before the bus witness, the witness excluded.
async fn notices_until_witness(stream: &mut UnixStream) -> Vec<(NoticeLevel, String)> {
    let mut notices = Vec::new();
    loop {
        if let Some((level, message)) = notice_of(&next_frame(stream).await) {
            if message == WITNESS {
                return notices;
            }
            notices.push((level, message));
        }
    }
}

/// Read until `count` non-witness notices arrived.
async fn take_notices(stream: &mut UnixStream, count: usize) -> Vec<(NoticeLevel, String)> {
    let mut notices = Vec::new();
    while notices.len() < count {
        if let Some((level, message)) = notice_of(&next_frame(stream).await) {
            assert_ne!(message, WITNESS, "witness is sent only after the notices");
            notices.push((level, message));
        }
    }
    notices
}

/// Six fields (second minute hour * * *): due exactly once, at `due`.
fn job(name: &str, prompt: &str, due: chrono::DateTime<chrono::Local>) -> ScheduledJob {
    use chrono::Timelike;
    let pattern = format!("{} {} {} * * *", due.second(), due.minute(), due.hour());
    ScheduledJob {
        name: name.into(),
        cron: croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Required)
            .build()
            .parse(&pattern)
            .unwrap(),
        prompt: prompt.into(),
        forward: false,
        timeout_secs: None,
    }
}

struct Daemon {
    server: Arc<AttachServer>,
    hold: Arc<Hold>,
    domain_tx: mpsc::UnboundedSender<AppEvent>,
    socket: PathBuf,
    shutdown: CancellationToken,
    run: tokio::task::JoinHandle<()>,
    cron_tx: mpsc::UnboundedSender<CronCompletion>,
    core: Arc<DaemonCore>,
    storage: Arc<dyn StoragePort>,
    workspace: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Daemon {
    async fn start() -> Self {
        let tmp = tempfile::tempdir().expect("workspace");
        let ws = tmp.path().to_path_buf();
        let storage: Arc<dyn StoragePort> = Arc::new(FileSystemStorage::with_workspace_root(
            sessions_dir(&ws),
            ws.clone(),
        ));
        let factory_storage = storage.clone();
        let factory_ws = ws.clone();
        let hold = Arc::new(Hold::default());
        let factory_hold = hold.clone();
        let core = Arc::new(DaemonCore::new(
            ws.clone(),
            Arc::new(ArcSwap::from_pointee(AppConfig::default())),
            Arc::new(NoOpMemory),
            storage.clone(),
            Arc::new(NoOpSecurity),
            Arc::new(NoOpPersona),
            Arc::new(rustain::adapters::rap::PeerTopicStore::new()),
            Box::new(move || {
                Ok(build_runtime(
                    factory_storage.clone(),
                    &factory_ws,
                    factory_hold.clone(),
                ))
            }),
        ));
        let (domain_tx, domain_rx) = mpsc::unbounded_channel();
        let (cron_tx, cron_rx) = mpsc::unbounded_channel();
        let server = AttachServer::new(
            core.clone(),
            Arc::new(tokio::sync::Mutex::new(Conversation {
                id: "fr191-daemon".into(),
                ..Default::default()
            })),
            domain_tx.clone(),
        );
        let socket = ws.join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind attach socket");
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(server.clone().run(
            listener,
            domain_rx,
            None,
            Some(cron_rx),
            shutdown.child_token(),
        ));
        Self {
            server,
            hold,
            domain_tx,
            socket,
            shutdown,
            run,
            cron_tx,
            core,
            storage,
            workspace: ws,
            _tmp: tmp,
        }
    }

    /// A bus event both tiers receive, after everything sent before it.
    fn witness(&self) {
        self.domain_tx
            .send(AppEvent::SystemNotice {
                conversation_id: None,
                level: NoticeLevel::Info,
                message: WITNESS.to_owned(),
            })
            .expect("forwarder running");
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(DEADLINE, self.run)
            .await
            .expect("attach server stops")
            .expect("attach server task");
    }
}

fn assert_body_free(message: &str) {
    for secret in [REPLY_CANARY, ERROR_CANARY, PROMPT_CANARY, "[cron:"] {
        assert!(
            !message.contains(secret),
            "notice leaked {secret}: {message}"
        );
    }
}

/// The real scheduler runs two jobs through the real daemon turn path: the
/// operator's trusted-local attachment gets exactly one status-only notice per
/// job, a peer attachment gets none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_cron_adapter_completion_and_failure_notify_only_the_trusted_local_attachment() {
    let daemon = Daemon::start().await;
    let mut local = attach(&daemon.socket, ConnectionTier::TrustedLocal, 51).await;
    let mut peer = attach(&daemon.socket, ConnectionTier::Peer, 52).await;

    let due = chrono::Local::now() + chrono::Duration::seconds(3);
    let (completion_tx, mut completion_rx) = mpsc::unbounded_channel();
    let adapter = CronSchedulerAdapter::new_loaded(
        daemon.workspace.join("cron.toml"),
        vec![
            job("daily-ok", &format!("ok {PROMPT_CANARY}"), due),
            job("daily-boom", &format!("boom {PROMPT_CANARY}"), due),
            job("daily-long", &format!("long {PROMPT_CANARY}"), due),
        ],
        daemon.core.clone(),
        completion_tx,
        Arc::new(NoOpChannel),
        daemon.storage.clone(),
        Duration::from_secs(600),
        8,
    );
    // The adapter's producer channel is the daemon's: bridge it unchanged so the
    // real `CronCompletion` values (typed outcome included) reach the real server.
    let bridge = tokio::spawn({
        let cron_tx = daemon.cron_tx.clone();
        async move {
            let mut outcomes = Vec::new();
            while outcomes.len() < 3 {
                let completion = completion_rx.recv().await.expect("producer open");
                outcomes.push((completion.job_name.clone(), completion.outcome));
                cron_tx.send(completion).expect("server open");
            }
            outcomes
        }
    });
    adapter.start_loop().await.unwrap();

    let mut notices = take_notices(&mut local, 3).await;
    let mut outcomes = tokio::time::timeout(DEADLINE, bridge)
        .await
        .expect("producer completions")
        .unwrap();
    adapter.shutdown_loop().await.unwrap();
    outcomes.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        outcomes,
        [
            ("daily-boom".to_string(), CronOutcome::Failed),
            ("daily-long".to_string(), CronOutcome::Incomplete),
            ("daily-ok".to_string(), CronOutcome::Completed),
        ]
    );

    notices.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        notices,
        [
            (
                NoticeLevel::Advisory,
                "Scheduled job 'daily-boom' failed.".to_string()
            ),
            (
                NoticeLevel::Advisory,
                "Scheduled job 'daily-long' stopped before finishing.".to_string()
            ),
            (
                NoticeLevel::Info,
                "Scheduled job 'daily-ok' completed.".to_string()
            ),
        ]
    );
    for (_, message) in &notices {
        assert_body_free(message);
    }

    // Positive witness: every earlier notice was already fanned out, so what is
    // left before it is the whole story. No duplicates for the local operator,
    // nothing at all for the peer.
    daemon.witness();
    assert_eq!(notices_until_witness(&mut local).await, Vec::new(), "local");
    assert_eq!(notices_until_witness(&mut peer).await, Vec::new(), "peer");
    daemon.stop().await;
}

/// A hand-built completion takes the same server path: one notice per
/// completion, the outcome typed by the producer, no body, no peer copy.
#[tokio::test]
async fn each_scheduler_outcome_yields_one_status_only_trusted_local_notice() {
    let daemon = Daemon::start().await;
    let mut local = attach(&daemon.socket, ConnectionTier::TrustedLocal, 61).await;
    let mut peer = attach(&daemon.socket, ConnectionTier::Peer, 62).await;
    for (name, outcome) in [
        ("a", CronOutcome::Completed),
        ("b", CronOutcome::Failed),
        ("c", CronOutcome::TimedOut),
        ("d", CronOutcome::Skipped),
        ("e", CronOutcome::Incomplete),
    ] {
        daemon
            .cron_tx
            .send(CronCompletion {
                job_name: name.into(),
                result_text: format!("{REPLY_CANARY} {ERROR_CANARY}"),
                outcome,
            })
            .unwrap();
    }
    let notices = take_notices(&mut local, 5).await;
    assert_eq!(
        notices,
        [
            (
                NoticeLevel::Info,
                "Scheduled job 'a' completed.".to_string()
            ),
            (
                NoticeLevel::Advisory,
                "Scheduled job 'b' failed.".to_string()
            ),
            (
                NoticeLevel::Advisory,
                "Scheduled job 'c' timed out.".to_string()
            ),
            (
                NoticeLevel::Advisory,
                "Scheduled job 'd' was skipped.".to_string()
            ),
            (
                NoticeLevel::Advisory,
                "Scheduled job 'e' stopped before finishing.".to_string()
            ),
        ]
    );
    for (_, message) in &notices {
        assert_body_free(message);
    }
    daemon.witness();
    assert_eq!(notices_until_witness(&mut local).await, Vec::new(), "local");
    assert_eq!(notices_until_witness(&mut peer).await, Vec::new(), "peer");
    daemon.stop().await;
}

/// A real terminal-origin turn keeps running after its writer detaches while the
/// provider is held. Trusted-local readers hear one body-free terminal
/// completion; a peer hears none; the composed channel gets the same summary
/// once, with no payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_terminal_turn_completes_with_one_local_notice_and_one_channel_summary() {
    detached_terminal_turn("hold", NoticeLevel::Info, "Terminal request completed.").await;
}

/// A repeated provider `EndTurn` never downgrades a completed turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_end_turn_still_reports_completed() {
    detached_terminal_turn(
        "hold twice",
        NoticeLevel::Info,
        "Terminal request completed.",
    )
    .await;
}

/// A provider that fails when the stream opens (no provider chunk at all)
/// still settles as one body-free "did not complete" notice and summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_open_failure_reports_did_not_complete_without_the_error_body() {
    detached_terminal_turn(
        "hold boom",
        NoticeLevel::Advisory,
        "Terminal request did not complete.",
    )
    .await;
}

async fn detached_terminal_turn(prompt: &str, level: NoticeLevel, expected: &str) {
    use rustain::adapters::daemon::protocol::{ClientFrame, write_frame};
    let daemon = Daemon::start().await;
    let (spy_tx, mut spy_rx) = mpsc::unbounded_channel();
    daemon
        .server
        .set_completion_channel(Arc::new(SpyChannel(spy_tx)));

    // The writer attaches first, so it holds the writer slot.
    let mut writer = UnixStream::connect(&daemon.socket).await.expect("connect");
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[80; 32]));
    {
        let (mut read, mut write) = writer.split();
        answer_attach_challenge(
            &mut read,
            &mut write,
            false,
            ConnectionTier::TrustedLocal,
            &signer,
        )
        .await
        .expect("signed attach");
    }
    match next_frame(&mut writer).await {
        DaemonFrame::AttachAck { granted_mode, .. } => {
            assert_eq!(granted_mode, AttachMode::ReadWrite)
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    let mut reader = attach(&daemon.socket, ConnectionTier::TrustedLocal, 81).await;
    let mut peer = attach(&daemon.socket, ConnectionTier::Peer, 82).await;

    write_frame(
        &mut writer,
        &ClientFrame::UserMessage {
            text: format!("{prompt} {PROMPT_CANARY}"),
            images: vec![],
        },
    )
    .await
    .unwrap();
    // The turn is live and the provider is held mid-stream.
    tokio::time::timeout(DEADLINE, daemon.hold.entered.notified())
        .await
        .expect("provider reached the hold");

    // Detach, then read the writer socket until the daemon closes it. The
    // `Detached` ack is best effort (the server drops the connection right
    // after queueing it), so it is ignored if it arrives; EOF is the barrier:
    // the registry entry is gone before it, so the turn settles with no
    // foreground writer once released.
    write_frame(&mut writer, &ClientFrame::Detach)
        .await
        .unwrap();
    while let Ok(Some(_)) =
        tokio::time::timeout(DEADLINE, read_frame::<_, DaemonFrame>(&mut writer))
            .await
            .expect("writer connection closes")
    {}
    assert!(
        spy_rx.try_recv().is_err(),
        "nothing settled while the provider is held"
    );

    daemon.hold.release.notify_one();
    let sent = tokio::time::timeout(DEADLINE, spy_rx.recv())
        .await
        .expect("channel summary")
        .expect("spy open");
    assert_eq!(sent, (expected.to_string(), None));

    // The provider's own turn-fatal notice (open-time failure) is not a
    // completion notice; completion notices are never turn-fatal.
    daemon.witness();
    let notice: Vec<_> = notices_until_witness(&mut reader)
        .await
        .into_iter()
        .filter(|(l, _)| !l.is_turn_fatal())
        .collect();
    assert_eq!(
        notice,
        [(level, expected.to_string())],
        "reader: exactly one"
    );
    assert_body_free(&notice[0].1);
    assert!(!notice[0].1.contains("hold"));
    let peer_notices: Vec<_> = notices_until_witness(&mut peer)
        .await
        .into_iter()
        .filter(|(l, _)| !l.is_turn_fatal())
        .collect();
    assert_eq!(peer_notices, Vec::new(), "peer");
    assert!(spy_rx.try_recv().is_err(), "the channel hears it once");
    daemon.stop().await;
}

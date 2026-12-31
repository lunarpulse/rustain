use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};

use agent_client_protocol::{self as acp, Client as _};
use anyhow::Result;
use futures::{AsyncRead, AsyncWrite, future::LocalBoxFuture};
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::adapters::cli::commands::AcpClientProfile;
use crate::domain::clock::{Clock, SystemClock};
use crate::domain::events::AppEvent;
use crate::domain::models::{AgentId, AppConfig, NodeState};
use crate::domain::ports::AuthStorePort;
use crate::infrastructure::subagent::{NodeJournal, NodeTree};

use super::agent::{
    AcpCoreFactory, AdmissionCleanup, CoreFactory, PermissionAsk, RustainAcpAgent, SessionNotify,
    SharedSessions,
};

/// Deterministic checkpoints for the real session bridge and SDK pump.
/// Entirely absent from ordinary builds; no production timers or telemetry.
#[cfg(feature = "test-instrumentation")]
pub mod permission_test_probe {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use tokio::sync::{broadcast, mpsc, oneshot};

    type Fence = mpsc::UnboundedSender<oneshot::Sender<usize>>;
    thread_local! {
        static BRIDGE: broadcast::Sender<(String, bool)> = broadcast::channel(64).0;
        static PUMP: RefCell<Option<Fence>> = const { RefCell::new(None) };
    }

    pub fn subscribe_bridge() -> broadcast::Receiver<(String, bool)> {
        BRIDGE.with(|bridge| bridge.subscribe())
    }

    pub(crate) fn reviewed(session: &str, forwarded: bool) {
        BRIDGE.with(|bridge| {
            let _ = bridge.send((session.to_owned(), forwarded));
        });
    }

    pub async fn pump_fence() -> usize {
        let sender = PUMP.with(|pump| pump.borrow().as_ref().expect("SDK pump registered").clone());
        let (tx, rx) = oneshot::channel();
        sender.send(tx).expect("SDK pump alive");
        rx.await.expect("SDK pump fence response")
    }

    pub(super) async fn instrument(
        pump: impl std::future::Future<Output = ()>,
        completed: Rc<Cell<usize>>,
    ) {
        let (tx, mut rx) = mpsc::unbounded_channel::<oneshot::Sender<usize>>();
        PUMP.with(|pump| *pump.borrow_mut() = Some(tx));
        tokio::pin!(pump);
        loop {
            tokio::select! {
                biased;
                _ = &mut pump => break,
                Some(ack) = rx.recv() => {
                    // Poll the actual pump after receiver cancellation. This is
                    // a readiness fence, not a sleep or a scheduling heuristic.
                    if futures::poll!(&mut pump).is_ready() {
                        let _ = ack.send(completed.get());
                        break;
                    }
                    let _ = ack.send(completed.get());
                }
            }
        }
        PUMP.with(|pump| *pump.borrow_mut() = None);
    }
}

/// Production id source: a unique nanoid per session (DD-2). Survives a
/// process restart — a counter would reset and collide with persisted ids.
pub fn default_acp_id_source() -> Rc<dyn Fn() -> String> {
    Rc::new(crate::domain::models::conversation::generate_conversation_id)
}

/// Deterministic id source for the in-process test seam: a monotonic counter
/// rooted at 1 so the first session is always `acp-1` (golden determinism).
/// Mirrors the injected-`Clock` pattern — production uses [`default_acp_id_source`].
pub fn deterministic_acp_id_source() -> Rc<dyn Fn() -> String> {
    let counter = Rc::new(Cell::new(1u64));
    Rc::new(move || {
        let n = counter.get();
        counter.set(n + 1);
        n.to_string()
    })
}
/// Observe a closed Unix input pipe without competing with the SDK reader.
/// POLLHUP is reported even when unread input remains in the pipe.
#[cfg(unix)]
async fn stdin_hangup() {
    loop {
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: 0,
            revents: 0,
        };
        // SAFETY: fd points to one initialized pollfd; a zero timeout does not block.
        if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents & libc::POLLHUP != 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[cfg(not(unix))]
async fn stdin_hangup() {
    std::future::pending().await
}

/// The process's stdout for the SDK. The caller keeps a clone: only this writer knows whether
/// a write it accepted has reached the pipe.
#[derive(Clone)]
struct SharedStdout(Arc<parking_lot::Mutex<tokio::io::Stdout>>);

impl tokio::io::AsyncWrite for SharedStdout {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0.lock()).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0.lock()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0.lock()).poll_shutdown(cx)
    }
}

/// Run rustain as an ACP agent over process stdio.
pub async fn run_acp(
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    client_profile: AcpClientProfile,
    persona: Arc<dyn crate::domain::ports::PersonaPort>,
) -> Result<()> {
    run_acp_recorded(
        app_config,
        workspace,
        model_override,
        client_profile,
        persona,
        None,
    )
    .await
}

/// [`run_acp`] with an optional local provider-trace recorder, scoped to
/// directly admitted stdio `session/prompt` turns.
pub(crate) async fn run_acp_recorded(
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    client_profile: AcpClientProfile,
    persona: Arc<dyn crate::domain::ports::PersonaPort>,
    recording: Option<crate::domain::ports::local_trace::TraceRecorder>,
) -> Result<()> {
    let mut stdout = SharedStdout(Arc::new(parking_lot::Mutex::new(tokio::io::stdout())));
    let outgoing = stdout.clone().compat_write();
    let incoming = tokio::io::stdin().compat();
    tracing::debug!(target: "acp", ?client_profile, "ACP client profile selected; R1 profiles are behavior-identical");
    // Story 23.1 (code review CR231-03, R2-03, R2-04): SIGINT/SIGTERM is
    // raced against the whole protocol IO, not observed through stdin, so a
    // client that stops reading stdout cannot hide it. The serve loop then
    // stops every MCP owner it composed and returns; exit 128 + signo.
    let signalled = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let eof_timeout = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let until = {
        let signalled = signalled.clone();
        let eof_timeout = eof_timeout.clone();
        Box::pin(async move {
            tokio::select! {
                signo = crate::adapters::stop_signal::next_stop_signal() => {
                    tracing::info!(target: "acp", signo, "interrupted: stopping sessions and MCP servers");
                    signalled.store(signo, std::sync::atomic::Ordering::Relaxed);
                    crate::adapters::stop_signal::exit_on_second_signal();
                }
                () = async {
                    stdin_hangup().await;
                    // Allow the SDK to drain input and responses normally. This
                    // matches the existing five-second MCP shutdown grace.
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                } => {
                    eof_timeout.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }) as LocalBoxFuture<'static, ()>
    };
    let core_factory = acp_core_factory(app_config.clone(), persona, None);
    let result = serve_acp_factory_until(
        outgoing,
        incoming,
        app_config,
        workspace,
        model_override,
        core_factory,
        until,
        recording,
    )
    .await;
    let signo = signalled.load(std::sync::atomic::Ordering::Relaxed);
    if signo != 0 {
        // Sessions and every composed MCP owner are already stopped. Exit
        // now: the blocking stdin read still pending on the runtime's thread
        // pool would otherwise hold the runtime's shutdown.
        std::process::exit(128 + signo);
    }
    if eof_timeout.load(std::sync::atomic::Ordering::Relaxed) {
        // A blocked Tokio stdout worker must not keep the process alive after
        // the owned-session cleanup has completed.
        std::process::exit(1);
    }
    // The SDK can finish while a response still waits on a full stdout that the client no
    // longer reads. `Ok` would let the runtime's shutdown wait for that write for good; an
    // error ends the process first.
    let drain = tokio::io::AsyncWriteExt::flush(&mut stdout);
    if tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .is_err()
    {
        anyhow::bail!("the ACP client closed its requests and stopped reading responses");
    }
    result
}

/// Serve ACP over caller-provided byte streams with production composition.
///
/// Tests use this seam with in-memory duplex streams; the CLI passes stdio. The
/// implementation still uses `AgentSideConnection::new`, so both paths exercise
/// the SDK JSON-RPC dispatcher and the same `!Send` LocalSet constraints.
pub async fn serve_acp_with_io<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    client_profile: AcpClientProfile,
    persona: Arc<dyn crate::domain::ports::PersonaPort>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    tracing::debug!(target: "acp", ?client_profile, "ACP client profile selected; R1 profiles are behavior-identical");
    let core_factory = acp_core_factory(app_config.clone(), persona, None);
    serve_acp_with_acp_core_factory(
        outgoing,
        incoming,
        app_config,
        workspace,
        model_override,
        core_factory,
    )
    .await
}

/// The production per-session ACP factory over an unstarted composition
/// (`probe = None`: the running host). A `[sandbox]` refusal (Landlock
/// required but unavailable) reaches the operator as a stderr line and the
/// client as the protocol error's data, never only the log (Story 23.1 review
/// CR231-07).
///
pub fn acp_core_factory(
    app_config: AppConfig,
    persona: Arc<dyn crate::domain::ports::PersonaPort>,
    probe: Option<crate::infrastructure::sandbox::SandboxProbe>,
) -> AcpCoreFactory {
    Rc::new(move |cwd, mcp_servers| {
        let probe = probe
            .clone()
            .unwrap_or_else(crate::infrastructure::sandbox::SandboxProbe::detect);
        crate::infrastructure::composition::build_acp_core_unstarted_with_probe(
            &app_config,
            cwd,
            false,
            mcp_servers,
            Arc::clone(&persona),
            &probe,
        )
        .map_err(|e| {
            tracing::error!("ACP build_acp_core failed: {e:#}");
            match e {
                crate::domain::errors::AdapterCompositionError::Sandbox(notice) => {
                    eprintln!("{notice}");
                    acp::Error::internal_error().data(serde_json::json!({ "sandbox": notice }))
                }
                crate::domain::errors::AdapterCompositionError::AdapterConstructionFailed {
                    port: crate::domain::models::PortDimension::Session,
                    source,
                    ..
                } => acp::Error::internal_error()
                    .data(serde_json::json!({ "session_store": source.to_string() })),
                _ => acp::Error::internal_error(),
            }
        })
    })
}

/// Serve ACP over caller-provided byte streams with injected turn composition.
///
/// This is the deterministic harness seam: tests can provide a `CliCore` backed
/// by a scripted provider while still driving real ACP JSON-RPC dispatch and the
/// real `turn::run_turn` call inside `RustainAcpAgent::prompt`.
async fn observe_acp_events(mut events: mpsc::UnboundedReceiver<AppEvent>) {
    while let Some(event) = events.recv().await {
        tracing::info!(?event, "ACP local lifecycle event");
    }
}
/// Decorate a per-session ACP factory once the durable ACP lifecycle seams
/// exist. Each resulting composite receives one shared runtime for all of its
/// MCP clients, so disconnect reaps the nodes created by that composite.
#[cfg(feature = "mcp")]
fn with_mcp_task_runtime(
    core_factory: AcpCoreFactory,
    node_tree: NodeTree,
    node_journal: Arc<NodeJournal>,
    workspace: std::path::PathBuf,
    domain_tx: mpsc::UnboundedSender<AppEvent>,
) -> AcpCoreFactory {
    Rc::new(move |cwd, mcp_servers| {
        let core = core_factory(cwd, mcp_servers)?;
        if let Some(composite) = core
            .tools
            .as_any()
            .downcast_ref::<crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter>(
        ) {
            let task_nodes: Arc<dyn crate::domain::ports::TaskNodes> = Arc::new(node_tree.clone());
            let supervised: Arc<dyn crate::domain::ports::SupervisedNodes> =
                Arc::new(node_tree.clone());
            let room: Arc<dyn crate::domain::ports::RoomJournal> =
                Arc::new(crate::infrastructure::subagent::NodeRoomJournal::new(
                    node_journal.clone(),
                    Some(domain_tx.clone()),
                ));
            let task_clock: Arc<dyn crate::domain::clock::Clock> =
                Arc::new(crate::domain::clock::SystemClock::default());
            let task_runtime = Arc::new(crate::adapters::mcp::task_driver::McpTaskRuntime::new(
                task_nodes,
                supervised,
                room.clone(),
                task_clock,
            ));
            // 17.5b (Task 6): wire the input-request artifact sink (AC3).
            let artifact_store: Arc<dyn crate::domain::ports::ArtifactStore> = Arc::new(
                crate::adapters::artifact::FileSystemArtifactStore::new(&workspace),
            );
            let artifact_host = crate::domain::models::HostBinding::new(
                "local",
                format!("workspace:{}", workspace.display()),
            );
            let coordinator_authority = crate::domain::models::CapabilityToken::r1_root(
                crate::domain::models::AgentId::root(),
            );
            let sink: Arc<dyn crate::domain::ports::ArtifactSink> =
                Arc::new(crate::infrastructure::subagent::JournalArtifactSink::new(
                    artifact_store,
                    room,
                    coordinator_authority.id,
                    artifact_host,
                    crate::domain::models::AgentId::local_operator(),
                ));
            task_runtime.set_artifact_sink(sink);
            for client in composite.mcp_clients() {
                client.set_task_runtime(Arc::clone(&task_runtime));
            }
        }
        Ok(core)
    })
}

pub async fn serve_acp_with_acp_core_factory<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    core_factory: AcpCoreFactory,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    serve_acp_factory_until(
        outgoing,
        incoming,
        app_config,
        workspace,
        model_override,
        core_factory,
        Box::pin(std::future::pending()),
        None,
    )
    .await
}

/// [`serve_acp_with_acp_core_factory`], also ending when `until` completes
/// (the stdio front door's stop signal): whatever the transport is doing,
/// sessions and every composed MCP owner are stopped before it returns.
async fn serve_acp_factory_until<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    core_factory: AcpCoreFactory,
    until: LocalBoxFuture<'static, ()>,
    recording: Option<crate::domain::ports::local_trace::TraceRecorder>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    let clock = Arc::new(SystemClock::default());
    let now_fn = {
        let clock = clock.clone();
        Arc::new(move || clock.wall_now_ms())
    };
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    #[cfg(feature = "mcp")]
    let domain_tx = event_tx.clone();
    let event_observer = tokio::spawn(observe_acp_events(event_rx));
    let node_journal = Arc::new(NodeJournal::open_workspace(&workspace).await?);
    let node_tree = NodeTree::with_event_tx(event_tx, now_fn)
        .with_journal(node_journal.clone())
        .with_host_binding(crate::infrastructure::subagent::current_host_binding(
            &workspace,
        ));
    #[cfg(feature = "mcp")]
    let core_factory = with_mcp_task_runtime(
        core_factory,
        node_tree.clone(),
        node_journal,
        workspace.clone(),
        domain_tx,
    );
    let auth_store: Arc<dyn AuthStorePort> =
        Arc::new(crate::adapters::auth_store::FileAuthStore::new());
    let result = serve_acp_inner(
        outgoing,
        incoming,
        app_config,
        model_override,
        core_factory,
        node_tree,
        workspace,
        default_acp_id_source(),
        auth_store,
        until,
        recording,
    )
    .await;
    event_observer.abort();
    result
}

pub async fn serve_acp_with_core_factory<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    workspace: PathBuf,
    model_override: Option<String>,
    core_factory: CoreFactory,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    let clock = Arc::new(SystemClock::default());
    let now_fn = {
        let clock = clock.clone();
        Arc::new(move || clock.wall_now_ms())
    };
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    #[cfg(feature = "mcp")]
    let domain_tx = event_tx.clone();
    let event_observer = tokio::spawn(observe_acp_events(event_rx));
    let node_journal = Arc::new(NodeJournal::open_workspace(&workspace).await?);
    let node_tree = NodeTree::with_event_tx(event_tx, now_fn)
        .with_journal(node_journal.clone())
        .with_host_binding(crate::infrastructure::subagent::current_host_binding(
            &workspace,
        ));
    let acp_factory: AcpCoreFactory = Rc::new(move |cwd, mcp_servers| {
        core_factory(cwd, mcp_servers).map(crate::infrastructure::composition::AcpCore::from)
    });
    #[cfg(feature = "mcp")]
    let acp_factory = with_mcp_task_runtime(
        acp_factory,
        node_tree.clone(),
        node_journal,
        workspace.clone(),
        domain_tx,
    );
    let result = serve_acp_with_acp_core_factory_and_node_tree(
        outgoing,
        incoming,
        app_config,
        model_override,
        acp_factory,
        node_tree,
        workspace,
        deterministic_acp_id_source(),
    )
    .await;
    event_observer.abort();
    result
}

pub async fn serve_acp_with_core_factory_and_node_tree<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    model_override: Option<String>,
    core_factory: CoreFactory,
    node_tree: NodeTree,
    default_workspace: PathBuf,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    let acp_factory: AcpCoreFactory = Rc::new(move |cwd, mcp_servers| {
        core_factory(cwd, mcp_servers).map(crate::infrastructure::composition::AcpCore::from)
    });
    serve_acp_with_acp_core_factory_and_node_tree(
        outgoing,
        incoming,
        app_config,
        model_override,
        acp_factory,
        node_tree,
        default_workspace,
        deterministic_acp_id_source(),
    )
    .await
}

/// Serve ACP with injected turn composition and an injected `NodeTree`.
///
/// This keeps production stdio unchanged while allowing integration tests to
/// assert that `session/new` materializes a Self node and EOF teardown removes it.
pub async fn serve_acp_with_acp_core_factory_and_node_tree<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    model_override: Option<String>,
    core_factory: AcpCoreFactory,
    node_tree: NodeTree,
    default_workspace: PathBuf,
    id_source: Rc<dyn Fn() -> String>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    let auth_store: Arc<dyn AuthStorePort> =
        Arc::new(crate::adapters::auth_store::FileAuthStore::new());
    serve_acp_with_acp_core_factory_and_node_tree_and_auth_store(
        outgoing,
        incoming,
        app_config,
        model_override,
        core_factory,
        node_tree,
        default_workspace,
        id_source,
        auth_store,
    )
    .await
}

pub async fn serve_acp_with_acp_core_factory_and_node_tree_and_auth_store<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    model_override: Option<String>,
    core_factory: AcpCoreFactory,
    node_tree: NodeTree,
    default_workspace: PathBuf,
    id_source: Rc<dyn Fn() -> String>,
    auth_store: Arc<dyn AuthStorePort>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    serve_acp_inner(
        outgoing,
        incoming,
        app_config,
        model_override,
        core_factory,
        node_tree,
        default_workspace,
        id_source,
        auth_store,
        Box::pin(std::future::pending()),
        None,
    )
    .await
}

/// All composed tool sets stay owned until their cleanup task finishes.
#[derive(Default)]
pub(crate) struct McpOwners {
    closed: Cell<bool>,
    tools: RefCell<Vec<McpOwner>>,
    drains: RefCell<tokio::task::JoinSet<()>>,
}

struct McpOwner {
    tools: Arc<dyn crate::domain::ports::ToolSetPort>,
    stopping: Option<tokio::sync::watch::Receiver<bool>>,
}

impl McpOwners {
    /// `factory`, recording each core it composes; refused once closed.
    fn admit(self: &Rc<Self>, factory: AcpCoreFactory) -> AcpCoreFactory {
        let owners = Rc::clone(self);
        Rc::new(move |cwd, mcp_servers| {
            if owners.closed.get() {
                return Err(acp::Error::internal_error());
            }
            // Record the core before its request can yield, including cores
            // that never reach the session map.
            let core = factory(cwd, mcp_servers)?;
            let mut entries = owners.tools.borrow_mut();
            if let Some(entry) = entries
                .iter()
                .find(|entry| Arc::ptr_eq(&entry.tools, &core.tools))
            {
                if entry.stopping.is_some() {
                    return Err(acp::Error::internal_error());
                }
            } else {
                entries.push(McpOwner {
                    tools: Arc::clone(&core.tools),
                    stopping: None,
                });
            }
            Ok(core)
        })
    }

    /// Run each stop in an owned task: cancelling the caller must not discard
    /// drained supervisor handles or interrupt child reaping.
    pub(crate) async fn stop(self: &Rc<Self>, tools: &Arc<dyn crate::domain::ports::ToolSetPort>) {
        let mut done = {
            let mut entries = self.tools.borrow_mut();
            let Some(entry) = entries
                .iter_mut()
                .find(|entry| Arc::ptr_eq(&entry.tools, tools))
            else {
                return;
            };
            if let Some(done) = &entry.stopping {
                done.clone()
            } else {
                let (tx, rx) = tokio::sync::watch::channel(false);
                entry.stopping = Some(rx.clone());
                let tools = Arc::clone(tools);
                let owners = Rc::clone(self);
                let mut drains = self.drains.borrow_mut();
                while let Some(result) = drains.try_join_next() {
                    if let Err(error) = result {
                        tracing::error!(%error, "ACP MCP cleanup task failed");
                    }
                }
                drains.spawn_local(async move {
                    stop_mcp_owner(&tools).await;
                    owners
                        .tools
                        .borrow_mut()
                        .retain(|entry| !Arc::ptr_eq(&entry.tools, &tools));
                    tx.send_replace(true);
                });
                rx
            }
        };
        while !*done.borrow_and_update() {
            if done.changed().await.is_err() {
                break;
            }
        }
    }

    async fn stop_orphans(self: &Rc<Self>) {
        loop {
            let orphan = self
                .tools
                .borrow()
                .iter()
                .find(|entry| entry.stopping.is_none() && Arc::strong_count(&entry.tools) == 1)
                .map(|entry| Arc::clone(&entry.tools));
            let Some(tools) = orphan else { break };
            self.stop(&tools).await;
        }
    }

    async fn stop_all(self: &Rc<Self>) {
        self.closed.set(true);
        let all: Vec<_> = self
            .tools
            .borrow()
            .iter()
            .map(|entry| Arc::clone(&entry.tools))
            .collect();
        for tools in all {
            self.stop(&tools).await;
        }
        let mut drains = std::mem::take(&mut *self.drains.borrow_mut());
        while let Some(result) = drains.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "ACP MCP cleanup task failed");
            }
        }
    }
}

async fn stop_mcp_owner(tools: &Arc<dyn crate::domain::ports::ToolSetPort>) {
    if let Some(composite) = tools
        .as_any()
        .downcast_ref::<crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter>(
    ) {
        composite.stop_mcp_connections().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_acp_inner<W, R>(
    outgoing: W,
    incoming: R,
    app_config: AppConfig,
    model_override: Option<String>,
    core_factory: AcpCoreFactory,
    node_tree: NodeTree,
    default_workspace: PathBuf,
    id_source: Rc<dyn Fn() -> String>,
    auth_store: Arc<dyn AuthStorePort>,
    until: LocalBoxFuture<'static, ()>,
    recording: Option<crate::domain::ports::local_trace::TraceRecorder>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + 'static,
    R: AsyncRead + Unpin + 'static,
{
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let owners = Rc::new(McpOwners::default());
            let child_cleanup = crate::adapters::stop_signal::ChildCleanupBarrier::default();
            let admission_cleanup = Rc::new(AdmissionCleanup::default());
            let core_factory = owners.admit(core_factory);
            let sessions: SharedSessions = Rc::new(RefCell::new(HashMap::new()));
            let cleanup_sessions = sessions.clone();
            let cleanup_tree = node_tree.clone();
            let (session_update_tx, mut session_update_rx) =
                mpsc::unbounded_channel::<SessionNotify>();
            let (permission_tx, mut permission_rx) = mpsc::unbounded_channel::<PermissionAsk>();
            let agent = RustainAcpAgent::new(
                app_config,
                core_factory,
                model_override,
                default_workspace,
                session_update_tx,
                permission_tx,
                sessions,
                node_tree,
                auth_store,
                child_cleanup.clone(),
                admission_cleanup.clone(),
                owners.clone(),
                id_source,
                recording,
            );
            // The SDK spawns a dispatcher and detached request handlers.
            // Track them so shutdown can stop and join them before the
            // session and MCP ownership snapshots are taken.
            let request_tasks = Rc::new(RefCell::new(
                HashMap::<u64, tokio::task::JoinHandle<()>>::new(),
            ));
            let spawned_tasks = Rc::clone(&request_tasks);
            let next_task = Cell::new(0_u64);
            let task_owners = Rc::clone(&owners);
            let (conn, handle_io) = acp::AgentSideConnection::new(
                agent,
                outgoing,
                incoming,
                move |fut: LocalBoxFuture<'static, ()>| {
                    let id = next_task.get();
                    next_task.set(id.wrapping_add(1));
                    let tasks = Rc::clone(&spawned_tasks);
                    let task_owners = Rc::clone(&task_owners);
                    let handle = tokio::task::spawn_local(async move {
                        struct RemoveTask(
                            Rc<RefCell<HashMap<u64, tokio::task::JoinHandle<()>>>>,
                            u64,
                        );
                        impl Drop for RemoveTask {
                            fn drop(&mut self) {
                                self.0.borrow_mut().remove(&self.1);
                            }
                        }
                        let _remove = RemoveTask(tasks, id);
                        fut.await;
                        task_owners.stop_orphans().await;
                    });
                    spawned_tasks.borrow_mut().insert(id, handle);
                },
            );
            let conn = Rc::new(conn);

            let update_conn = conn.clone();
            tokio::task::spawn_local(async move {
                while let Some(SessionNotify { notification, ack }) = session_update_rx.recv().await
                {
                    let _ = ack.send(update_conn.session_notification(notification).await);
                }
            });

            let permission_conn = conn.clone();
            #[cfg(feature = "test-instrumentation")]
            let completed = Rc::new(Cell::new(0));
            #[cfg(feature = "test-instrumentation")]
            let observed_completed = completed.clone();
            let permission_pump = async move {
                while let Some(PermissionAsk { request, mut ack }) = permission_rx.recv().await {
                    // Story 19.20c: cancellation drops the asking receiver.
                    // Retire an unanswered SDK call before serving the next ask;
                    // its late response must never settle a later approval.
                    tokio::select! {
                        biased;
                        _ = ack.closed() => {}
                        response = permission_conn.request_permission(request) => {
                            let _ = ack.send(response);
                        }
                    }
                    #[cfg(feature = "test-instrumentation")]
                    completed.set(completed.get() + 1);
                }
            };
            #[cfg(feature = "test-instrumentation")]
            tokio::task::spawn_local(permission_test_probe::instrument(
                permission_pump,
                observed_completed,
            ));
            #[cfg(not(feature = "test-instrumentation"))]
            tokio::task::spawn_local(permission_pump);

            // The stop signal ends serving whatever the transport is doing (a
            // blocked stdout write included); then no new core is admitted
            // before the cleanup snapshot (code review R2-03, R2-04).
            let result = tokio::select! {
                result = handle_io => result.map_err(anyhow::Error::from),
                () = until => Ok(()),
            };
            owners.closed.set(true);
            // Direct-child ownership is supervised independently of session,
            // approval, and MCP cleanup work.
            let child_cleanup_task = tokio::task::spawn_local(async move {
                child_cleanup.close_and_wait().await;
            });
            let tasks = std::mem::take(&mut *request_tasks.borrow_mut());
            for task in tasks.values() {
                task.abort();
            }
            for (_, task) in tasks {
                let _ = task.await;
            }
            admission_cleanup.wait().await;
            // The session map is the ownership ledger for this ACP server.
            // Never infer transport membership from NodeTree ownership: the
            // tree may be shared with unrelated Self-rooted runtimes.
            let cleanup: Vec<_> = cleanup_sessions
                .borrow()
                .iter()
                .map(|(session_id, state)| {
                    (
                        session_id.clone(),
                        state.cancel.clone(),
                        Arc::clone(&state.core.approval),
                        state.conversation_id.clone(),
                    )
                })
                .collect();
            for (session_id, cancel, approval, conversation_id) in cleanup {
                let was_cancelled = cancel.is_cancelled();
                // EOF must cancel execution before the LocalSet is dropped.
                // Settle here as well: the scheduler need not be polled again
                // after transport shutdown. cancel_by_source is idempotent.
                cancel.cancel();
                approval
                    .cancel_by_source(
                        &crate::domain::models::ApprovalSource::AcpSession {
                            session_id: session_id.clone(),
                            conversation_id,
                        },
                        crate::domain::services::approval_runtime::CancelReason::SourceAborted,
                    )
                    .await;
                // Task 4 teardown order: terminal + deregister BEFORE the
                // (time-bounded) MCP reap, so a hung child cannot leave a
                // non-terminal registered node.
                let agent_id = AgentId::from_validated(session_id);
                let terminal_state = if was_cancelled {
                    NodeState::Cancelled
                } else {
                    NodeState::Completed
                };
                cleanup_tree.set_state(&agent_id, terminal_state).await;
                cleanup_tree.deregister(&agent_id).await;
            }
            // Stop and join all owners, including displaced and in-flight cores.
            owners.stop_all().await;
            child_cleanup_task.await.map_err(anyhow::Error::from)?;
            result
        })
        .await
}

#[cfg(all(test, feature = "mcp", unix))]
mod mcp_startup_tests {
    use super::*;
    use crate::domain::models::{McpServerSource, McpServerSpec, McpTransport};

    #[tokio::test]
    async fn production_factory_injects_runtime_before_mcp_discovery() {
        const CHILD: &str = "RUSTAIN_TEST_2310_ACP_DISCOVERY_CHILD";
        if crate::infrastructure::utils::env_var_trimmed(CHILD).is_none() {
            let data = tempfile::tempdir_in(env!("HOME")).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::production_factory_injects_runtime_before_mcp_discovery"
                    )
                    .split_once("::")
                    .unwrap()
                    .1,
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("RUSTAIN_DATA_DIR", data.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed; 0 failed"),
                "{}\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }

        let workspace = tempfile::tempdir().unwrap();
        let capture = workspace.path().join("discover.json");
        let spec = McpServerSpec {
            id: "capture".into(),
            transport: McpTransport::Stdio,
            command: Some("/bin/sh".into()),
            args: vec![
                "-c".into(),
                "IFS= read -r line; printf '%s\\n' \"$line\" > \"$1\"; cat >/dev/null".into(),
                "capture".into(),
                capture.to_string_lossy().into_owned(),
            ],
            env: Default::default(),
            url: None,
            persistent: false,
            source: McpServerSource::Workspace,
        };
        let factory = acp_core_factory(
            AppConfig::default(),
            Arc::new(crate::adapters::noop::NoOpPersona),
            None,
        );

        // Starting registers a supervisor before returning, independent of
        // when the child gets scheduled and writes its discovery frame.
        let unstarted = factory(workspace.path(), std::slice::from_ref(&spec)).unwrap();
        let composite = unstarted
            .tools
            .as_any()
            .downcast_ref::<crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter>()
            .unwrap();
        assert!(!composite.has_mcp_connection_supervisors());
        assert!(!composite.mcp_clients()[0].has_task_runtime());
        composite.stop_mcp_connections().await;

        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let journal = Arc::new(NodeJournal::open_workspace(workspace.path()).await.unwrap());
        let tree =
            NodeTree::with_event_tx(event_tx.clone(), Arc::new(|| 0)).with_journal(journal.clone());
        let decorated = with_mcp_task_runtime(
            factory,
            tree,
            journal,
            workspace.path().to_path_buf(),
            event_tx,
        );
        let core = decorated(workspace.path(), &[spec]).unwrap();
        let composite = core
            .tools
            .as_any()
            .downcast_ref::<crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter>()
            .unwrap();
        assert!(composite.mcp_clients()[0].has_task_runtime());
        assert!(!composite.has_mcp_connection_supervisors());
        composite.start_mcp_connections();
        let initialize = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(contents) = tokio::fs::read_to_string(&capture).await {
                    if !contents.trim().is_empty() {
                        break contents;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("MCP discovery was not sent");
        let request: serde_json::Value = serde_json::from_str(&initialize).unwrap();
        assert_eq!(request["method"], "server/discover");
        assert!(request.pointer(
            "/params/_meta/io.modelcontextprotocol~1clientCapabilities/extensions/io.modelcontextprotocol~1tasks"
        ).is_some(), "durable task capability missing from discovery: {request}");
        composite.stop_mcp_connections().await;
    }
}

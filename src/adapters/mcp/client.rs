//! MCP client adapter — thin wrapper around `rmcp` for stdio transport.

use std::future::Future;
use std::sync::Arc;
use std::sync::MutexGuard; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: C3-R5-01, synchronous registration, never held across await
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// Global counter for MCP tool_use_id generation to avoid timestamp collisions.
static MCP_TOOL_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Process-lifetime D2 warning registry. Server IDs are stable across adapter
/// reconstruction and profile reload, so the same configured server warns once
/// even if its endpoint is edited during the process.
static PLAINTEXT_NOTICE_SERVERS: std::sync::OnceLock<
    tokio::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    CallToolResponse, ClientCapabilities, ClientConfig, Implementation, ListToolsResult,
    ProtocolVersion, Tool,
};
use rmcp::service::{
    ClientLifecycleMode, Peer, RoleClient, RunningService, serve_client_with_lifecycle_and_ct,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::domain::models::HealthSummary;
use crate::domain::models::{McpConnectionState, McpServerSpec, McpTransport};

use super::child_handle::{ChildHandle, ForceStop};
use super::error::{HttpFailureKind, McpError};
use super::http;
use super::task_driver::McpTaskRuntime;
use super::task_transport::PeerTaskTransport;
use super::tasks::{self, CreateTaskReply};

/// 9.9 AC6 — the failure class of the last connect attempt, stored as a plain
/// integer so `health_summary()` can read it without a lock (A9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FailureClass {
    /// Anything that predates this story: spawn failures, handshake failures,
    /// timeouts. Keeps the existing generic action.
    Generic = 0,
    /// A transport ↔ field inconsistency in the config entry (AC2).
    Config = 1,
    /// The HTTP endpoint could not be reached at all.
    Unreachable = 2,
    /// The host name did not resolve.
    Dns = 3,
    /// `401` + `WWW-Authenticate`.
    Auth = 4,
    /// The server answered badly (`5xx` or a refused protocol response).
    ServerError = 5,
}

impl FailureClass {
    fn from_error(error: &McpError) -> Self {
        match error {
            McpError::InvalidConfig(_) => Self::Config,
            McpError::Http { kind, .. } => match kind {
                HttpFailureKind::Unreachable => Self::Unreachable,
                HttpFailureKind::DnsFailure => Self::Dns,
                HttpFailureKind::AuthRequired => Self::Auth,
                HttpFailureKind::ServerError => Self::ServerError,
            },
            _ => Self::Generic,
        }
    }

    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Config,
            2 => Self::Unreachable,
            3 => Self::Dns,
            4 => Self::Auth,
            5 => Self::ServerError,
            _ => Self::Generic,
        }
    }

    /// The operator-facing next step. Paired with the state's metric by
    /// `health_summary()`; the house idiom is a terse imperative phrase
    /// (`client.rs` already ships "check server logs", "use a supported
    /// transport"). `profile_defined` is whether the server is defined in the
    /// operator profile: only such a server can receive a static token.
    fn action(self, profile_defined: bool) -> &'static str {
        match self {
            Self::Generic => "restart rustain or fix server config",
            Self::Config => "fix the mcp config entry for this server",
            Self::Unreachable => "start the server or check the url",
            Self::Dns => "fix the host name in the url",
            Self::Auth if profile_defined => "set the auth token env var (see docs/mcp.md)",
            Self::Auth => {
                "a static token is attached only to a server defined in the operator profile; define it there and remove or rename the workspace entry with the same id (see docs/mcp.md)"
            }
            Self::ServerError => "check server logs",
        }
    }
}

struct McpClientService {
    adapter: std::sync::Weak<McpClientAdapter>,
    tasks_capable: bool,
    generation: u64,
    owner_cancel: CancellationToken,
}
/// Cleans up an unpublished connection before its transport is dropped.
struct AttemptGuard<'a> {
    client: &'a McpClientAdapter,
    generation: u64,
    token: CancellationToken,
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        let _attempts = self.client.attempts();
        if self.client.running_generation.load(Ordering::SeqCst) == self.generation {
            return;
        }
        for (generation, handle) in _attempts.iter() {
            if *generation == self.generation {
                handle.kill_group();
            }
        }
        self.token.cancel();
        if self.client.expired.load(Ordering::SeqCst)
            && !self.client.is_stopping()
            && self.client.next_generation.load(Ordering::SeqCst) == self.generation
            && matches!(self.client.state(), McpConnectionState::Connecting { .. })
        {
            self.client.set_state(McpConnectionState::NotConnected);
        }
    }
}

struct ShutdownGuard<'a> {
    client: &'a McpClientAdapter,
    complete: bool,
}

impl Drop for ShutdownGuard<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.client.signal_shutdown();
        }
        let _attempts = self.client.attempts();
        self.client
            .active_disconnects
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// Drop the guard before dropping an in-flight SDK future and its transport.
struct GuardedAttempt<'a, F> {
    _guard: AttemptGuard<'a>,
    future: std::pin::Pin<Box<F>>,
}

impl<F: Future> Future for GuardedAttempt<'_, F> {
    type Output = F::Output;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.future.as_mut().poll(cx)
    }
}

impl McpClientService {
    fn new(
        adapter: std::sync::Weak<McpClientAdapter>,
        tasks_capable: bool,
        generation: u64,
        owner_cancel: CancellationToken,
    ) -> Self {
        Self {
            adapter,
            tasks_capable,
            generation,
            owner_cancel,
        }
    }
}

/// Preferred protocol revision used by discovery and the version display.
pub fn offered_protocol_version() -> String {
    ProtocolVersion::LATEST.to_string()
}

fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    }
}

fn is_expired_http_session(error: &rmcp::service::ServiceError) -> bool {
    matches!(error, rmcp::service::ServiceError::TransportSend(error)
        if matches!(error.error.downcast_ref::<rmcp::transport::streamable_http_client::StreamableHttpError<reqwest13::Error>>(),
            Some(rmcp::transport::streamable_http_client::StreamableHttpError::SessionExpired)))
}

fn safe_init_error(error: rmcp::service::ClientInitializeError) -> McpError {
    use rmcp::service::ClientInitializeError as E;
    match error {
        E::Cancelled => McpError::Cancelled,
        E::LegacyFallbackFailed { fallback, .. } => safe_init_error(*fallback),
        E::JsonRpcError(error) => {
            McpError::HandshakeFailed(format!("peer JSON-RPC error code {}", error.code.0))
        }
        E::TransportError { .. } | E::ConnectionClosed(_) => {
            McpError::HandshakeFailed("transport failure during startup".into())
        }
        _ => McpError::HandshakeFailed("invalid or incompatible startup response".into()),
    }
}

fn safe_service_detail(error: &rmcp::service::ServiceError) -> String {
    use rmcp::service::ServiceError as E;
    match error {
        E::McpError(error) => format!("peer JSON-RPC error code {}", error.code.0),
        E::TransportSend(_) | E::TransportClosed => "transport closed".into(),
        E::Cancelled { .. } => "request cancelled".into(),
        E::Timeout { .. } => "request timed out".into(),
        E::SubscriptionLagged { .. } => "subscription lagged".into(),
        _ => "invalid or unsupported peer response".into(),
    }
}

fn safe_service_error(error: rmcp::service::ServiceError, listing: bool) -> McpError {
    use rmcp::service::ServiceError as E;
    match error {
        E::Cancelled { .. } => McpError::Cancelled,
        E::TransportClosed | E::TransportSend(_) => {
            McpError::TransportClosed("transport closed".into())
        }
        other if listing => McpError::ToolsListFailed(safe_service_detail(&other)),
        other => McpError::CallToolFailed(safe_service_detail(&other)),
    }
}

impl ClientHandler for McpClientService {
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        if self.tasks_capable {
            capabilities.extensions = Some(std::collections::BTreeMap::from([(
                rmcp::model::TASKS_EXTENSION_ID.to_owned(),
                serde_json::Map::new(),
            )]));
        }
        ClientConfig::new(
            capabilities,
            Implementation::new("rustain", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::LATEST)
    }

    fn on_tool_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<rmcp::service::RoleClient>,
    ) -> impl std::future::Future<Output = ()> + std::marker::Send + '_ {
        async {
            if let Some(adapter) = self.adapter.upgrade() {
                adapter.handle_tool_list_changed(self.generation).await;
            }
        }
    }
}

/// What [`McpClientAdapter::force_stop_children`] had to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildReap {
    /// Every child was already gone (or none was spawned).
    Gone,
    /// At least one child was still running: it was SIGKILLed and observed to exit.
    Killed,
    /// A child (or its group) did not exit within the shared bound.
    Stuck,
    /// No termination mechanism could be acquired for a child: it MAY STILL BE
    /// RUNNING and stays tracked. Never treated as gone.
    Unstopped,
}

/// Per-server MCP client handle.
///
/// Uses `std::sync::RwLock` for `state` and `cached_tools` because these are
/// quick clone operations never held across `.await` points. This follows
/// tokio's recommendation: prefer `std::sync` when the lock is held briefly
/// and synchronously. The `running` field uses `tokio::sync::Mutex` because
/// it may be held across `.await` during connect/disconnect.
pub struct McpClientAdapter {
    pub(crate) spec: McpServerSpec,
    state: std::sync::RwLock<McpConnectionState>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01 — quick clone reads for status panel, never held across .await
    cached_tools: std::sync::RwLock<Option<Vec<Tool>>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01 — quick clone reads for tool list, never held across .await
    quarantined_tools: std::sync::RwLock<std::collections::HashSet<String>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: synchronous catalog access, never held across await
    running: tokio::sync::Mutex<Option<RunningService<RoleClient, McpClientService>>>,
    reconnect_attempts: AtomicU32,
    cancel_token: std::sync::RwLock<CancellationToken>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01 — quick clone for cancel token, never held across .await
    event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>>,
    self_weak: std::sync::RwLock<Option<std::sync::Weak<McpClientAdapter>>>,
    connect_lock: tokio::sync::Mutex<()>,
    disconnect_lock: tokio::sync::Mutex<()>,
    refresh_lock: tokio::sync::Mutex<()>,
    expired: AtomicBool,
    expired_generation: AtomicU64,
    stopping: AtomicBool,
    active_disconnects: AtomicU32,
    /// Injected at composition; only connections created with a runtime
    /// advertise tasks, and unsolicited unnegotiated tasks are refused.
    task_runtime: std::sync::OnceLock<Arc<McpTaskRuntime>>,
    /// 9.9 AC6: the class of the most recent connect failure, so
    /// `health_summary()` can pair the state's metric with a class-specific
    /// ACTION. An `AtomicU8` and not a lock on purpose — the untagged
    /// `std::sync::*Lock` ratchet is at 4/4 with zero headroom (A9), and
    /// widening the persisted `McpConnectionState` enum would churn every
    /// status-panel fixture for one string.
    last_failure_class: AtomicU8,
    /// Story C-3 (C3-R2-01/02): one pidfd handle per spawn attempt, keyed by a
    /// generation id. Closing one attempt's service forgets only its own entry.
    child_attempts: std::sync::Mutex<Vec<(u64, Arc<ChildHandle>)>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: C3-R5-01, sync registration, never held across an await
    /// Generation counter for spawn attempts.
    next_generation: AtomicU64,
    /// Generation of the attempt whose service is currently stored in `running`.
    running_generation: AtomicU64,
    /// Loopback verdict parsed once from the configured HTTP URL. The same
    /// value gates the D2 notice and travels into both adapter and doctor
    /// timeout errors.
    http_local: Option<bool>,
    /// Story 23.1 — the sandbox manager and ceiling policy applied at every
    /// stdio spawn (see [`Self::with_sandbox`]).
    sandbox: Option<(
        Arc<dyn crate::domain::ports::SandboxManager>,
        crate::domain::models::SandboxPolicy,
    )>,
    /// Story 23.11 (`mcp-oauth`): credential selection and sign-in authority for
    /// an approved numeric-loopback HTTP destination. `None`: legacy behaviour.
    #[cfg(feature = "mcp-oauth")]
    oauth: Option<Arc<super::oauth::OauthHost>>,
    /// The exact bearer each connection generation sent (static or OAuth), so a
    /// response is checked against the credential of *that* request.
    #[cfg(feature = "mcp-oauth")]
    request_bearers: std::sync::Mutex<Vec<(u64, Arc<super::oauth::Secret>)>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: 23.11, synchronous lookup, never held across an await
    /// The last connection attempt carried an approved (managed) credential.
    #[cfg(feature = "mcp-oauth")]
    oauth_managed: AtomicBool,
    /// A refusal or an auth failure of a managed credential ended the attempt:
    /// the automatic reconnect loop must not select a credential again.
    #[cfg(feature = "mcp-oauth")]
    oauth_terminal: AtomicBool,
}

impl McpClientAdapter {
    pub fn new(
        spec: McpServerSpec,
        event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>>,
    ) -> Self {
        let http_local = match (spec.transport, spec.url.as_ref()) {
            (McpTransport::Http, Some(url)) => url
                .parse_url()
                .ok()
                .map(|parsed| http::parsed_url_is_loopback(&parsed)),
            _ => None,
        };
        Self {
            spec,
            state: std::sync::RwLock::new(McpConnectionState::NotConnected), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01
            cached_tools: std::sync::RwLock::new(None), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01
            quarantined_tools: std::sync::RwLock::new(std::collections::HashSet::new()),
            running: tokio::sync::Mutex::new(None),
            reconnect_attempts: AtomicU32::new(0),
            cancel_token: std::sync::RwLock::new(CancellationToken::new()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-09-01
            event_tx,
            self_weak: std::sync::RwLock::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            disconnect_lock: tokio::sync::Mutex::new(()),
            refresh_lock: tokio::sync::Mutex::new(()),
            expired: AtomicBool::new(false),
            expired_generation: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            active_disconnects: AtomicU32::new(0),
            task_runtime: std::sync::OnceLock::new(),
            last_failure_class: AtomicU8::new(FailureClass::Generic as u8),
            child_attempts: std::sync::Mutex::new(Vec::new()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: C3-R5-01
            next_generation: AtomicU64::new(0),
            running_generation: AtomicU64::new(0),
            http_local,
            sandbox: None,
            #[cfg(feature = "mcp-oauth")]
            oauth: super::oauth::installed_host(),
            #[cfg(feature = "mcp-oauth")]
            request_bearers: std::sync::Mutex::new(Vec::new()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: 23.11
            #[cfg(feature = "mcp-oauth")]
            oauth_managed: AtomicBool::new(false),
            #[cfg(feature = "mcp-oauth")]
            oauth_terminal: AtomicBool::new(false),
        }
    }

    /// Story 23.1 (AC9) — confine every stdio spawn of this server with
    /// `manager` under the session ceiling `policy` (`WorkspaceWrite{W,
    /// network: true}`; `Permissive` when the sandbox is off). Without it the
    /// server spawns unconfined (tests and contexts that bind no sandbox).
    pub fn with_sandbox(
        mut self,
        manager: Arc<dyn crate::domain::ports::SandboxManager>,
        policy: crate::domain::models::SandboxPolicy,
    ) -> Self {
        self.sandbox = Some((manager, policy));
        self
    }

    /// Story 23.11 — bind the OAuth host (`mcp-oauth`).
    #[cfg(feature = "mcp-oauth")]
    pub fn with_oauth(mut self, host: Arc<super::oauth::OauthHost>) -> Self {
        self.oauth = Some(host);
        self
    }

    #[cfg(feature = "mcp-oauth")]
    fn remember_bearer(&self, generation: u64, bearer: Option<super::oauth::Secret>) {
        let mut bearers = self
            .request_bearers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bearers.retain(|(existing, _)| *existing != generation);
        if let Some(bearer) = bearer {
            bearers.push((generation, Arc::new(bearer)));
        }
        let excess = bearers.len().saturating_sub(4);
        bearers.drain(..excess);
    }

    /// Reject the whole response when it echoes the bearer its request carried
    /// (before any cache, projection, log, model dispatch or persistence).
    #[cfg(feature = "mcp-oauth")]
    fn reject_reflection<T: serde::Serialize>(
        &self,
        generation: u64,
        response: &T,
    ) -> Result<(), super::oauth::Refusal> {
        let bearer = self
            .request_bearers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(existing, _)| *existing == generation)
            .map(|(_, bearer)| Arc::clone(bearer));
        match bearer {
            Some(bearer) => super::oauth::guard::require_clean_response(response, &bearer),
            None => Ok(()),
        }
    }

    /// Choose the credential of a new HTTP connection. Returns the anchored
    /// client an approved destination must use.
    #[cfg(feature = "mcp-oauth")]
    async fn select_oauth_credential(
        &self,
        url: &str,
        config: &mut rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig,
        local: bool,
        generation: u64,
    ) -> Result<Option<reqwest13::Client>, McpError> {
        use super::oauth::{Prepared, Refusal, Secret};
        let legacy_static = config.auth_header.take();
        let Some(host) = &self.oauth else {
            self.remember_bearer(generation, legacy_static.clone().map(Secret::new));
            config.auth_header = legacy_static;
            return Ok(None);
        };
        // A static bearer that another effective server could also read (same
        // normalized variable or the shared one) is refused for both sides.
        let prepared = if legacy_static.is_some() && host.static_collides(&self.spec.id) {
            Err(Refusal::Collision)
        } else {
            tokio::time::timeout(
                Duration::from_secs(10),
                host.prepare(&self.spec, url, legacy_static.clone()),
            )
            .await
            .unwrap_or(Err(Refusal::Timeout))
        };
        match prepared {
            Ok(Prepared::Unmanaged) => {
                self.oauth_managed.store(false, Ordering::SeqCst);
                self.remember_bearer(generation, legacy_static.clone().map(Secret::new));
                config.auth_header = legacy_static;
                Ok(None)
            }
            Ok(Prepared::Managed(credential)) => {
                self.oauth_managed.store(true, Ordering::SeqCst);
                config.auth_header = Some(credential.bearer.expose().to_owned());
                self.remember_bearer(generation, Some(credential.bearer));
                Ok(Some(credential.client))
            }
            Err(refusal) => {
                let error = match refusal {
                    Refusal::SignInRequired
                    | Refusal::ReauthorizationRequired
                    | Refusal::Busy
                    | Refusal::Unavailable => McpError::Http {
                        kind: HttpFailureKind::AuthRequired,
                        local,
                        detail: refusal.to_string(),
                    },
                    other => McpError::InvalidConfig(other.to_string()),
                };
                self.record_failure_class(FailureClass::from_error(&error));
                self.oauth_terminal.store(true, Ordering::SeqCst);
                self.handle_connection_failure(&error.to_string());
                Err(error)
            }
        }
    }

    fn attempts(&self) -> MutexGuard<'_, Vec<(u64, Arc<ChildHandle>)>> {
        self.child_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Pids of the stdio children registered and not yet observed exited (test
    /// and diagnostics aid; the pid is informational, never a kill authority).
    pub async fn live_child_pids(&self) -> Vec<u32> {
        self.attempts()
            .iter()
            .filter(|(_, handle)| !handle.has_exited())
            .map(|(_, handle)| handle.pid())
            .collect()
    }

    /// Forget one attempt's child record (its cleanup completed); every other
    /// attempt stays registered for shutdown.
    fn forget_generation(&self, generation: u64) {
        self.attempts()
            .retain(|(existing, _)| *existing != generation);
    }

    /// After a normal disconnect: make sure THIS attempt's child is gone (bounded)
    /// and forget it only when it is; otherwise it stays tracked for shutdown.
    /// Direct child only: wrapper descendants are not stopped (see `child_handle`).
    async fn settle_generation(&self, generation: u64, bound: Duration) {
        let handle = self
            .attempts()
            .iter()
            .find(|(existing, _)| *existing == generation)
            .map(|(_, handle)| Arc::clone(handle));
        let Some(handle) = handle else { return };
        match handle.force_stop(bound).await {
            ForceStop::AlreadyExited | ForceStop::Killed => self.forget_generation(generation),
            ForceStop::Stuck | ForceStop::Unstopped => {
                tracing::warn!(server = %self.spec.id, pid = handle.pid(), "MCP child not confirmed gone after disconnect; kept for shutdown");
            }
        }
    }

    /// Story C-3 (AD-11, C3-R3-01/02) — force-stop EVERY live spawn attempt of
    /// this client CONCURRENTLY under ONE shared deadline (all are signalled at
    /// once and observed against the same `bound`, so N generations never
    /// multiply the budget). Each attempt's direct child is SIGKILLed through its
    /// pidfd; `waitpid` is never called. Attempts that stopped are forgotten;
    /// attempts that did NOT stop (`Stuck`, or `Unstopped`: no pidfd or a failed
    /// syscall) stay tracked and are reported, never counted as gone.
    pub async fn force_stop_children(&self, bound: Duration) -> ChildReap {
        let attempts: Vec<(u64, Arc<ChildHandle>)> = self
            .attempts()
            .iter()
            .map(|(generation, handle)| (*generation, Arc::clone(handle)))
            .collect();
        let outcomes =
            futures::future::join_all(attempts.iter().map(|(generation, handle)| async move {
                (*generation, handle.pid(), handle.force_stop(bound).await)
            }))
            .await;
        let mut result = ChildReap::Gone;
        let mut stopped = Vec::new();
        for (generation, pid, outcome) in outcomes {
            match outcome {
                ForceStop::AlreadyExited => stopped.push(generation),
                ForceStop::Killed => {
                    stopped.push(generation);
                    if result == ChildReap::Gone {
                        result = ChildReap::Killed;
                    }
                }
                ForceStop::Stuck => {
                    result = ChildReap::Stuck;
                }
                ForceStop::Unstopped => {
                    tracing::error!(
                        server = %self.spec.id,
                        pid,
                        "this MCP child could not be force-stopped (no pidfd or a failed syscall): it may still be running"
                    );
                    if result != ChildReap::Stuck {
                        result = ChildReap::Unstopped;
                    }
                }
            }
        }
        if !stopped.is_empty() {
            self.attempts()
                .retain(|(generation, _)| !stopped.contains(generation));
        }
        result
    }

    /// Inject the 17.5a task runtime (called once by the composition root).
    pub fn set_task_runtime(&self, runtime: Arc<McpTaskRuntime>) {
        let _ = self.task_runtime.set(runtime);
    }

    pub fn set_self_weak(&self, weak: std::sync::Weak<McpClientAdapter>) {
        *self.self_weak.write().unwrap() = Some(weak);
    }

    pub fn server_id(&self) -> &str {
        &self.spec.id
    }

    pub(crate) fn reconnectable_after_expiry(&self) -> bool {
        self.expired.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> McpConnectionState {
        self.state.read().unwrap().clone()
    }

    pub fn cached_tools(&self) -> Option<Vec<Tool>> {
        self.cached_tools.read().unwrap().clone()
    }

    /// Never silently reuse a read-only authorization for a changed HTTP tool.
    /// Removed names are also quarantined so stale invocations cannot revive.
    fn filter_catalog(&self, mut tools: Vec<Tool>, preserve: bool) -> Vec<Tool> {
        tools.retain(|tool| {
            crate::adapters::mcp::tool_projection::is_representable_mcp_tool_name(
                self.server_id(),
                &tool.name,
            )
        });
        if self.http_local.is_none() {
            return tools;
        }
        let mut blocked = self.quarantined_tools.write().unwrap();
        if preserve {
            if let Some(previous) = self.cached_tools.read().unwrap().as_ref() {
                for old in previous {
                    let current = tools.iter().find(|tool| tool.name == old.name);
                    let was_read_only = old
                        .annotations
                        .as_ref()
                        .and_then(|a| a.read_only_hint)
                        .unwrap_or(false);
                    let is_read_only = current
                        .and_then(|tool| tool.annotations.as_ref())
                        .and_then(|a| a.read_only_hint)
                        .unwrap_or(false);
                    if current.is_none() || (was_read_only && !is_read_only) {
                        blocked.insert(old.name.to_string());
                    }
                }
            }
        } else {
            blocked.clear();
        }
        tools.retain(|tool| !blocked.contains(tool.name.as_ref()));
        tools
    }

    /// Number of cached tools (0 if not yet connected).
    /// Reads `cached_tools.len()` — sync, in-policy under `CONFORMANCE_EXCEPTION_STD_SYNC_LOCK`.
    pub fn tool_count(&self) -> usize {
        self.cached_tools
            .read()
            .unwrap()
            .as_ref()
            .map_or(0, |v| v.len())
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.read().unwrap().clone()
    }

    fn record_failure_class(&self, class: FailureClass) {
        self.last_failure_class.store(class as u8, Ordering::SeqCst);
        #[cfg(feature = "mcp-oauth")]
        if class == FailureClass::Auth && self.oauth_managed.load(Ordering::SeqCst) {
            self.oauth_terminal.store(true, Ordering::SeqCst);
        }
    }

    /// Story 23.11: whether the last attempt carried an approved credential.
    fn oauth_managed(&self) -> bool {
        #[cfg(feature = "mcp-oauth")]
        {
            self.oauth_managed.load(Ordering::SeqCst)
        }
        #[cfg(not(feature = "mcp-oauth"))]
        {
            false
        }
    }

    /// Story 23.11: whether the automatic reconnect loop must stop because the
    /// last attempt was ended by an OAuth refusal or a managed-credential auth
    /// failure (no silent re-selection; only a newly requested operation selects).
    pub(crate) fn oauth_terminal(&self) -> bool {
        #[cfg(feature = "mcp-oauth")]
        {
            self.oauth_terminal.load(Ordering::SeqCst)
        }
        #[cfg(not(feature = "mcp-oauth"))]
        {
            false
        }
    }

    /// 9.9 AC9 (D2, warn-and-allow, ratified at SCP approval): a plaintext
    /// `http://` URL pointed off loopback gets ONE warning per server for the
    /// process lifetime — a log line **and** a real `AppEvent::SystemNotice`
    /// the TUI turns into a `FeedbackBlock` — and then the connection proceeds.
    ///
    /// ⚑ Both halves matter. `emit_transport_warnings`' doc comment has claimed
    /// "SystemNotice" since Story 9.1 while the body only called
    /// `tracing::warn!`, and `tracing` reaches `~/.rustain/rustain.log` and
    /// never the TUI (A10). A log line alone is not a warning the operator sees.
    async fn emit_plaintext_notice_once(
        &self,
        url: &crate::domain::models::redacted_url::RedactedUrl,
    ) {
        let mut warned = PLAINTEXT_NOTICE_SERVERS
            .get_or_init(|| tokio::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .await;
        if !warned.insert(self.spec.id.clone()) {
            return;
        }
        drop(warned);

        // Story C-3 (AD-12b): the notice names scheme, host and port ONLY. The
        // redacting `Display` form strips userinfo but keeps path and query,
        // which can carry a secret, and this text reaches logs and (in the
        // daemon) attachments. `expose_url()` reaches the connect call and
        // nothing else (A8).
        let origin = url.origin_display();
        let message = format!(
            "MCP server '{}': connecting over plaintext http to a non-loopback host ({origin}); \
             traffic and any auth token are unencrypted. Use https for remote servers.",
            self.spec.id
        );
        tracing::warn!("{message}");
        if let Some(tx) = &self.event_tx {
            // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 9.9 AC9 — McpClientAdapter
            // owns an `UnboundedSender<AppEvent>` (`ctx.domain_tx`), not an
            // `EventBus`; the sibling `McpConnectionStateChanged` emission in
            // this same file uses the identical channel and event_bus.rs
            // projects it. Routing this one notice differently would mean two
            // channels out of one adapter.
            let _ = tx.send(crate::domain::events::AppEvent::SystemNotice {
                conversation_id: None,
                level: crate::domain::models::NoticeLevel::Warning,
                message,
            });
        }
    }

    /// Classify a caller-owned timeout without reparsing the endpoint.
    ///
    /// `rustain doctor` has a shorter budget than the adapter handshake. It
    /// must preserve the same loopback verdict rather than synthesizing a
    /// transport-blind, exit-neutral timeout.
    pub fn timeout_error(&self, seconds: u64) -> McpError {
        match self.http_local {
            Some(local) => McpError::Http {
                kind: HttpFailureKind::Unreachable,
                local,
                detail: format!("no response within the {seconds}s caller budget"),
            },
            None => McpError::Timeout(seconds),
        }
    }

    /// 9.9 AC8 (D1) — the single D1 boundary message, shared by both guards:
    /// the `call_tool` decode arm (where a task-shaped reply lands over HTTP,
    /// measured at T0.3(2)) and `materialize_task` (the last line before
    /// `runtime.start_task` mints a durable node). One message, two call sites.
    fn refuse_task_off_stdio(&self) -> McpError {
        let transport = match self.spec.transport {
            McpTransport::Stdio => "stdio",
            McpTransport::Http => "http",
            McpTransport::Sse => "sse",
        };
        let reason = format!(
            "MCP tasks require the stdio transport; server '{}' speaks {transport} — \
             run this server over stdio, or ask its author for a non-task tool",
            self.spec.id
        );
        tracing::warn!(
            server = %self.spec.id,
            "{reason}"
        );
        McpError::Unsupported(reason)
    }

    fn emit_state_change(&self, new_state: &McpConnectionState) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(crate::domain::events::AppEvent::McpConnectionStateChanged {
                server_id: self.spec.id.clone(),
                state: new_state.clone(),
                source_profile: match &self.spec.source {
                    crate::domain::models::McpServerSource::Profile { profile_name } => {
                        Some(profile_name.clone())
                    }
                    _ => None,
                },
            });
        }
    }

    fn set_state(&self, new_state: McpConnectionState) {
        let mut guard = self.state.write().unwrap();
        self.emit_state_change(&new_state);
        *guard = new_state;
    }

    pub async fn connect(&self) -> Result<(), McpError> {
        let _connect_guard = self.connect_lock.lock().await;
        self.connect_locked().await
    }

    async fn connect_locked(&self) -> Result<(), McpError> {
        // P-6: Guard against concurrent invocations
        {
            let current = self.state.read().unwrap();
            if matches!(
                *current,
                McpConnectionState::Connected { .. }
                    | McpConnectionState::Connecting { .. }
                    | McpConnectionState::Reconnecting { .. }
            ) {
                return Ok(());
            }
        }

        // 17.5a (D1/P2): mint a fresh owner token for THIS session. `disconnect`
        // cancels the previous one and leaves it cancelled so a task that
        // materializes mid-teardown is refused admission (`start_task` checks
        // `owner_cancel.is_cancelled()`).
        {
            let _attempts = self.attempts();
            if self.is_stopping() {
                return Err(McpError::Cancelled);
            }
            let mut ct = self.cancel_token.write().unwrap();
            if ct.is_cancelled() {
                *ct = CancellationToken::new();
            }
        }

        // The supervisor owns the parent across retries. An unpublished attempt
        // may cancel only its child, while shutdown cancels the parent and all
        // generations derived from it.
        let ct = self.cancel_token().child_token();
        let attempt_generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let started = now_unix();
        self.set_state(McpConnectionState::Connecting {
            attempt: 1,
            started_at_ms: started,
        });
        let _attempt_guard = AttemptGuard {
            client: self,
            generation: attempt_generation,
            token: ct.clone(),
        };

        // 9.9 AC2 (A17): the fail-closed gate for a per-entry config fault.
        // The parsers deliberately KEEP a malformed entry so its healthy
        // siblings survive (ruling A1); the fault becomes visible here, as
        // `ConnectionFailed { last_error }` in the adapter status panel.
        if let Err(reason) = self.spec.validate_transport_fields() {
            self.record_failure_class(FailureClass::Config);
            self.handle_connection_failure(&reason);
            return Err(McpError::InvalidConfig(reason));
        }

        // 9.9 AC10 / ADR-06-08: SSE is rejected forever — a separate endpoint
        // pair the MCP spec deprecated in 2025-03-26. ⚑ Streamable HTTP's SSE
        // *response stream* is a different thing and is fully supported below.
        if self.spec.transport == McpTransport::Sse {
            let reason = super::SSE_UNSUPPORTED;
            self.set_state(McpConnectionState::Unsupported {
                reason: reason.to_string(),
            });
            return Err(McpError::Unsupported(reason.to_string()));
        }

        // Spawn once, before the handshake timeout; Auto uses the same transport
        // for discovery and any legacy fallback.
        // Each connection, including HTTP, has an independent generation.
        // Story 23.11: a stdio child must not start while stored OAuth grants
        // exist and children cannot be proved unable to read them (every build).
        if self.spec.transport == McpTransport::Stdio
            && let Some(reason) = crate::adapters::child_env::grant_guard_refusal()
        {
            self.record_failure_class(FailureClass::Config);
            self.handle_connection_failure(reason);
            return Err(McpError::SpawnFailed(reason.to_owned()));
        }
        #[cfg(feature = "mcp-oauth")]
        if self.spec.transport == McpTransport::Stdio
            && let Some(host) = &self.oauth
            && let Err(refusal) = host.guard_child_spawn()
        {
            let reason = refusal.to_string();
            self.record_failure_class(FailureClass::Config);
            self.handle_connection_failure(&reason);
            return Err(McpError::SpawnFailed(reason));
        }
        let stdio_transport = match self.spec.transport {
            McpTransport::Stdio => {
                // P-14, and 9.9 A2: command validation is STDIO-SPECIFIC. An
                // HTTP-only spec has no command, so this must never run for it.
                let command = self.spec.command.as_deref().ok_or_else(|| {
                    McpError::InvalidConfig(format!(
                        "MCP server '{}': transport = \"stdio\" requires a `command`",
                        self.spec.id
                    ))
                })?;
                if command.is_empty() {
                    let reason = format!(
                        "command resolved to empty string for server '{}'",
                        self.spec.id
                    );
                    return Err(McpError::SpawnFailed(reason));
                }

                let mut cmd = Command::new(command);
                cmd.args(&self.spec.args);
                // Q-6 AC1: inherited app-owned credentials are omitted first;
                // the server's own explicit `env` entries are applied after.
                crate::adapters::child_env::omit_app_credentials(&mut cmd);
                for (k, v) in &self.spec.env {
                    cmd.env(k, v);
                }
                cmd.kill_on_drop(true);
                // Story 23.1 (AC9, review M1): the server runs in its own
                // session, so it leads its own process group (shutdown stops
                // wrapper descendants with the leader, `ChildHandle::kill_group`)
                // and has no controlling terminal; it runs under the session
                // ceiling policy and everything it starts inherits the domain.
                // A confinement failure fails the start: never spawned
                // unconfined.
                crate::adapters::child_env::new_session(&mut cmd);
                if let Some((manager, policy)) = &self.sandbox
                    && let Err(e) = manager.apply(&mut cmd, policy).await
                {
                    let reason =
                        format!("MCP server '{}' could not be sandboxed: {e}", self.spec.id);
                    self.record_failure_class(FailureClass::Generic);
                    self.handle_connection_failure(&reason);
                    return Err(McpError::SpawnFailed(reason));
                }

                // Serialize spawn/registration with disconnect's cancellation and
                // group signalling; a stopped attempt must not spawn afterwards.
                let mut attempts = self.attempts();
                if ct.is_cancelled() || self.is_stopping() {
                    return Err(McpError::Cancelled);
                }
                let spawned =
                    super::task_transport::StrictStdioTransport::new(cmd).map_err(|e| {
                        // Q-6 AC1: the expanded command may carry the value of a
                        // dedicated server-scoped variable; report the server and
                        // the OS error kind only.
                        let reason = format!(
                            "failed to spawn the command of MCP server '{}': {:?}",
                            self.spec.id,
                            e.kind()
                        );
                        self.record_failure_class(FailureClass::Generic);
                        self.handle_connection_failure(&reason);
                        McpError::SpawnFailed(reason)
                    })?;
                // C3-R2-01/02, C3-R5-01: take a pidfd handle on the child while it
                // is still unreaped and register it under a fresh attempt generation
                // with NO `.await` between the spawn and the publication, so shutdown
                // can force-stop every live attempt even when the future that owns
                // its transport is dropped or aborted at any later await.
                if let Some(pid) = spawned.id() {
                    attempts.retain(|(_, existing)| !existing.has_exited());
                    attempts.push((attempt_generation, Arc::new(ChildHandle::open(pid))));
                }
                drop(attempts);
                Some(spawned)
            }
            McpTransport::Http => None,
            McpTransport::Sse => unreachable!("SSE is refused above"),
        };
        let _transport_guard = AttemptGuard {
            client: self,
            generation: attempt_generation,
            token: ct.clone(),
        };

        // ⚑ THE loopback answer was computed ONCE at adapter construction (A7).
        // It gates the D2 notice AND travels into every HTTP failure below so
        // `rustain doctor` never performs a second check that can disagree.
        //
        // The rmcp config is built here too, so `expose_url()` — the ONE call in
        // this file, at the connect call and nowhere else (A8) — happens once.
        let http_prepared = match (self.spec.transport, self.spec.url.as_ref()) {
            (McpTransport::Http, Some(url)) => {
                let Some(local) = self.http_local else {
                    return Err(McpError::InvalidConfig(format!(
                        "MCP server '{}': HTTP URL was not parseable",
                        self.spec.id
                    )));
                };
                let parsed = url
                    .parse_url()
                    .expect("transport fields validated before HTTP preparation");
                if parsed.scheme() == "http" && !local {
                    self.emit_plaintext_notice_once(url).await;
                }
                let exposed = url.expose_url();
                #[cfg_attr(not(feature = "mcp-oauth"), allow(unused_mut))]
                let mut config = http::transport_config(&self.spec, exposed);
                #[cfg(feature = "mcp-oauth")]
                let oauth_client = self
                    .select_oauth_credential(exposed, &mut config, local, attempt_generation)
                    .await?;
                #[cfg(not(feature = "mcp-oauth"))]
                let oauth_client: Option<reqwest13::Client> = None;
                Some((local, config, oauth_client))
            }
            _ => None,
        };
        let http_local = http_prepared.as_ref().map(|(local, _, _)| *local);

        if ct.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            GuardedAttempt {
                _guard: AttemptGuard {
                    client: self,
                    generation: attempt_generation,
                    token: ct.clone(),
                },
                future: Box::pin(async {
                    let service = McpClientService::new(
                        self.self_weak.read().unwrap().clone().unwrap_or_default(),
                        self.spec.transport == McpTransport::Stdio
                            && self.task_runtime.get().is_some(),
                        attempt_generation,
                        ct.clone(),
                    );
                    let running = match self.spec.transport {
                        McpTransport::Stdio => serve_client_with_lifecycle_and_ct(
                            service,
                            stdio_transport.expect("stdio transport prepared above"),
                            lifecycle(),
                            ct.clone(),
                        )
                        .await
                        .map_err(safe_init_error)?,
                        McpTransport::Http => {
                            // Guaranteed by `validate_transport_fields` above; answered
                            // rather than unwrapped so a future caller that skips the
                            // gate degrades instead of panicking.
                            let Some((local, config, oauth_client)) = http_prepared else {
                                return Err(McpError::InvalidConfig(format!(
                                    "MCP server '{}': transport = \"http\" requires a `url`",
                                    self.spec.id
                                )));
                            };
                            serve_client_with_lifecycle_and_ct(
                                service,
                                http::build_transport(config, oauth_client)?,
                                lifecycle(),
                                ct.clone(),
                            )
                            .await
                            .map_err(|e| {
                                let error = http::classify_init_error(e, local);
                                self.record_failure_class(FailureClass::from_error(&error));
                                error
                            })?
                        }
                        McpTransport::Sse => unreachable!("SSE is refused above"),
                    };

                    self.start_list_change_subscription(
                        running.peer().clone(),
                        attempt_generation,
                        ct.clone(),
                    )
                    .await;
                    let tools = match running.list_tools(None).await {
                        Ok(list) => {
                            // The whole response (cursor and metadata included) is
                            // inspected before it is destructured or cached.
                            #[cfg(feature = "mcp-oauth")]
                            if let Err(refusal) = self.reject_reflection(attempt_generation, &list)
                            {
                                let error = McpError::Http {
                                    kind: HttpFailureKind::ServerError,
                                    local: http_local.unwrap_or(false),
                                    detail: refusal.to_string(),
                                };
                                self.record_failure_class(FailureClass::from_error(&error));
                                return Err(error);
                            }
                            list.tools
                        }
                        Err(e) if self.spec.transport == McpTransport::Http => {
                            let error = http::classify_service_error(
                                e,
                                http_local.expect("HTTP loopback verdict prepared above"),
                            );
                            self.record_failure_class(FailureClass::from_error(&error));
                            return Err(error);
                        }
                        Err(e) => {
                            if ct.is_cancelled()
                                || matches!(e, rmcp::service::ServiceError::Cancelled { .. })
                            {
                                return Err(McpError::Cancelled);
                            }
                            let now = now_unix();
                            let reason = safe_service_detail(&e);
                            // P-7: Set Degraded state and store running service
                            self.set_state(McpConnectionState::Degraded {
                                since_ms: now,
                                reason: reason.clone(),
                            });
                            {
                                let mut running_guard = self.running.lock().await;
                                if ct.is_cancelled() {
                                    return Err(McpError::Cancelled);
                                }
                                *running_guard = Some(running);
                                self.running_generation
                                    .store(attempt_generation, Ordering::SeqCst);
                            }
                            return Err(McpError::ToolsListFailed(reason));
                        }
                    };

                    let mut running_guard = self.running.lock().await;
                    if ct.is_cancelled() {
                        return Err(McpError::Cancelled);
                    }
                    let tools = self.filter_catalog(tools, self.expired.load(Ordering::SeqCst));
                    let tool_count = tools.len();
                    *self.cached_tools.write().unwrap() = Some(tools);
                    *running_guard = Some(running);
                    self.running_generation
                        .store(attempt_generation, Ordering::SeqCst);
                    self.expired.store(false, Ordering::SeqCst);
                    self.set_state(McpConnectionState::Connected {
                        connected_at_ms: now_unix(),
                        tool_count,
                    });

                    Ok(())
                }),
            },
        )
        .await;

        match result {
            Ok(Ok(())) => {
                self.reconnect_attempts.store(0, Ordering::SeqCst);
                #[cfg(feature = "mcp-oauth")]
                self.oauth_terminal.store(false, Ordering::SeqCst);
                Ok(())
            }
            // P-7: Degraded is a partial success — don't overwrite with ConnectionFailed
            Ok(Err(McpError::ToolsListFailed(_))) => {
                Err(McpError::ToolsListFailed("server in degraded state".into()))
            }
            Ok(Err(McpError::Cancelled)) => Err(McpError::Cancelled),
            Ok(Err(e)) => {
                self.handle_connection_failure(&e.to_string());
                Err(e)
            }
            Err(_timeout) => {
                // 9.9 AC6(a): a host that accepts the connection and then never
                // answers is *unreachable* to the operator, not a nameless
                // timeout — and the doctor still needs the loopback answer to
                // tier it. Stdio keeps the pre-9.9 `Timeout(10)` verbatim.
                let (err, reason) = match http_local {
                    Some(local) => {
                        let err = McpError::Http {
                            kind: HttpFailureKind::Unreachable,
                            local,
                            detail: "no response within the 10s handshake budget".to_string(),
                        };
                        self.record_failure_class(FailureClass::from_error(&err));
                        let reason = err.to_string();
                        (err, reason)
                    }
                    // Verbatim pre-9.9 string — the stdio path is unchanged.
                    None => (McpError::Timeout(10), "timeout after 10s".to_string()),
                };
                self.handle_connection_failure(&reason);
                Err(err)
            }
        }
    }

    fn handle_connection_failure(&self, reason: &str) {
        let attempts = self.reconnect_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_state(McpConnectionState::ConnectionFailed {
            attempts,
            last_error: reason.to_string(),
        });
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst) || self.active_disconnects.load(Ordering::SeqCst) != 0
    }

    fn begin_disconnect(&self) -> ShutdownGuard<'_> {
        let _attempts = self.attempts();
        self.active_disconnects.fetch_add(1, Ordering::SeqCst);
        self.expired.store(false, Ordering::SeqCst);
        ShutdownGuard {
            client: self,
            complete: false,
        }
    }

    /// Fence new spawn attempts without closing the live peer.
    pub(crate) fn begin_shutdown(&self) {
        let _attempts = self.attempts();
        self.stopping.store(true, Ordering::SeqCst);
        self.expired.store(false, Ordering::SeqCst);
    }

    /// Signal live groups before cancellation can release their leaders.
    pub(crate) fn signal_shutdown(&self) {
        let attempts = self.attempts();
        self.stopping.store(true, Ordering::SeqCst);
        self.expired.store(false, Ordering::SeqCst);
        self.signal_attempts_locked(&attempts);
    }

    fn signal_attempts_locked(&self, attempts: &[(u64, Arc<ChildHandle>)]) {
        for (_, handle) in attempts.iter() {
            handle.kill_group();
        }
        self.cancel_token().cancel();
    }

    fn signal_attempts(&self) {
        let attempts = self.attempts();
        self.signal_attempts_locked(&attempts);
    }

    pub async fn disconnect(&self) -> Result<(), McpError> {
        let mut shutdown_guard = self.begin_disconnect();
        let _disconnect_guard = self.disconnect_lock.lock().await;
        // Let task drivers send their cooperative cancels while the peer lives.
        // A slow driver continues its own cleanup after this bounded grace period.
        if let Some(runtime) = self.task_runtime.get() {
            let runtime = Arc::clone(runtime);
            let mut cleanup = tokio::spawn(async move { runtime.kill_all_tasks().await });
            if tokio::time::timeout(Duration::from_secs(2), &mut cleanup)
                .await
                .is_err()
            {
                tracing::warn!(server = %self.spec.id, "MCP task cancellation exceeded its grace period");
            }
        }
        self.signal_attempts();
        let _connect_guard = self.connect_lock.lock().await;

        {
            let mut running_guard = self.running.lock().await;
            if let Some(mut running) = running_guard.take() {
                let closed = self.running_generation.swap(0, Ordering::SeqCst);
                let _ = tokio::time::timeout(Duration::from_secs(1), running.close()).await;
                // Confirm the direct child through its pidfd. Descendants that
                // left the group (`setsid`) are not stopped.
                // A newer attempt's child (a retry spawned after this service was
                // stored) stays registered (C3-R2-02).
                if closed != 0 {
                    self.settle_generation(closed, Duration::from_secs(1)).await;
                }
            }
        }
        match self.force_stop_children(Duration::from_secs(1)).await {
            ChildReap::Stuck => {
                tracing::error!(server = %self.spec.id, "MCP child did not exit within the shutdown bound")
            }
            ChildReap::Unstopped => {
                tracing::error!(server = %self.spec.id, "MCP child could not be stopped and remains tracked")
            }
            ChildReap::Gone | ChildReap::Killed => {}
        }

        self.set_state(McpConnectionState::NotConnected);
        shutdown_guard.complete = true;
        Ok(())
    }

    pub fn health_summary(&self) -> HealthSummary {
        let state = self.state();
        match &state {
            McpConnectionState::Connected { tool_count, .. } => {
                HealthSummary::healthy(format!("tools: {tool_count}"))
            }
            McpConnectionState::Degraded { reason, .. } => {
                HealthSummary::degraded(reason.clone(), "check server logs")
            }
            McpConnectionState::Reconnecting { attempt, .. } => {
                HealthSummary::degraded(format!("reconnecting {attempt}/5"), "wait or restart")
            }
            McpConnectionState::ConnectionFailed { last_error, .. } => {
                // 9.9 AC6: the metric names the condition (it is the classified
                // error's own Display) and the ACTION is class-specific — three
                // distinct HTTP classes must not collapse onto one sentence.
                let class = FailureClass::from_u8(self.last_failure_class.load(Ordering::SeqCst));
                let profile_defined = matches!(
                    self.spec.source,
                    crate::domain::models::McpServerSource::Profile { .. }
                );
                HealthSummary::error(last_error.clone(), class.action(profile_defined))
            }
            McpConnectionState::Unsupported { reason } => {
                HealthSummary::error(reason.clone(), "use a supported transport")
            }
            _ => HealthSummary::unknown(),
        }
    }

    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<crate::domain::models::ToolResult, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if !crate::adapters::mcp::tool_projection::is_representable_mcp_tool_name(
            self.server_id(),
            tool_name,
        ) {
            return Err(McpError::CallToolFailed(
                "tool cannot be represented in the MCP catalog".into(),
            ));
        }
        if self.expired.load(Ordering::SeqCst) {
            let _connect_guard = tokio::select! {
                guard = self.connect_lock.lock() => guard,
                _ = cancel.cancelled() => return Err(McpError::Cancelled),
            };
            if self.expired.load(Ordering::SeqCst) {
                let result = tokio::select! {
                    result = self.connect_locked() => result,
                    _ = cancel.cancelled() => Err(McpError::Cancelled),
                };
                result?;
            }
        }
        let running_guard = self.running.lock().await;
        let running = running_guard
            .as_ref()
            .ok_or(McpError::TransportClosed("not connected".into()))?;
        let peer = running.peer().clone();
        let tasks_advertised = running.service().tasks_capable;
        let owner_cancel = running.service().owner_cancel.clone();
        #[cfg(feature = "mcp-oauth")]
        let request_generation = self.running_generation.load(Ordering::SeqCst);
        if self.http_local.is_some()
            && !self
                .cached_tools
                .read()
                .unwrap()
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|tool| tool.name == tool_name))
        {
            return Err(McpError::CallToolFailed(
                "tool is not in the current MCP catalog".into(),
            ));
        }
        drop(running_guard);

        let params = if let Some(args) = arguments.as_object().cloned() {
            rmcp::model::CallToolRequestParams::new(tool_name.to_string()).with_arguments(args)
        } else {
            return Err(McpError::CallToolFailed(
                "arguments must be a JSON object".into(),
            ));
        };
        let result = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(60), peer.call_tool_once(params)) => match r {
                Ok(Ok(CallToolResponse::Complete(result))) => result,
                Ok(Ok(CallToolResponse::Task(result))) => {
                    if self.spec.transport != McpTransport::Stdio {
                        return Err(self.refuse_task_off_stdio());
                    }
                    if !tasks_advertised
                        || !peer.peer_info().is_some_and(|info| info.capabilities.supports_tasks())
                    {
                        return Err(McpError::TaskProtocol(
                            "server returned a task without mutual task support".into(),
                        ));
                    }
                    return self.materialize_task(peer, owner_cancel, CreateTaskReply {
                        result_type: "task".into(),
                        task: tasks::from_sdk_task(result.task),
                    }).await;
                }
                Ok(Ok(CallToolResponse::InputRequired(_))) => {
                    return Err(McpError::CallToolFailed(
                        "tool requires unsupported client input".into(),
                    ));
                }
                Ok(Ok(_)) => return Err(McpError::CallToolFailed("unsupported tool response".into())),
                Ok(Err(e)) => {
                    if let Some(local) = self.http_local {
                        let expired = is_expired_http_session(&e);
                        let error = http::classify_service_error(e, local);
                        if expired {
                            self.expire_http_connection(&peer).await;
                        }
                        return Err(error);
                    }
                    return Err(safe_service_error(e, false));
                }
                Err(_) => return Err(McpError::Timeout(60)),
            },
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
        };
        #[cfg(feature = "mcp-oauth")]
        if let Err(refusal) = self.reject_reflection(request_generation, &result) {
            return Err(McpError::CallToolFailed(refusal.to_string()));
        }

        let seq = MCP_TOOL_ID_SEQ.fetch_add(1, Ordering::SeqCst);
        let tool_use_id = format!("mcp-{}-{}", chrono::Utc::now().timestamp_millis(), seq);
        Ok(super::tool_projection::project_rmcp_result(
            result,
            tool_use_id,
        ))
    }

    /// Materialize a mutually supported stdio task in the durable runtime.
    async fn materialize_task(
        &self,
        peer: Peer<RoleClient>,
        owner_cancel: CancellationToken,
        reply: CreateTaskReply,
    ) -> Result<crate::domain::models::ToolResult, McpError> {
        // Refuse HTTP before creating any durable state.
        if self.spec.transport != McpTransport::Stdio {
            return Err(self.refuse_task_off_stdio());
        }
        let runtime = self
            .task_runtime
            .get()
            .ok_or_else(|| McpError::TaskProtocol("task runtime is not available".into()))?;
        let transport = Arc::new(PeerTaskTransport::new(peer));
        runtime
            .start_task(&self.spec.id, reply, transport, owner_cancel)
            .await
    }

    /// Send an arbitrary custom request for the integration fixture.
    pub async fn send_custom_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let running_guard = self.running.lock().await;
        let running = running_guard
            .as_ref()
            .ok_or(McpError::TransportClosed("not connected".into()))?;
        let peer = running.peer().clone();
        drop(running_guard);

        let request = rmcp::model::ClientRequest::CustomRequest(rmcp::model::CustomRequest::new(
            method,
            Some(params),
        ));
        match peer.send_request(request).await {
            Ok(result) => serde_json::to_value(result)
                .map_err(|_| McpError::TaskProtocol("custom response serialization failed".into())),
            Err(e) => Err(safe_service_error(e, false)),
        }
    }

    // Erase this future at the expiry boundary: rediscovery can install a
    // subscription whose refresh can itself observe expiry.
    fn expire_http_connection<'a>(
        &'a self,
        peer: &'a Peer<RoleClient>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let mut guard = self.running.lock().await;
            let same_connection = guard.as_ref().is_some_and(|running| {
                match (peer.peer_info(), running.peer().peer_info()) {
                    (Some(old), Some(current)) => Arc::ptr_eq(&old, &current),
                    _ => false,
                }
            });
            if same_connection {
                let attempts = self.attempts();
                if self.is_stopping() {
                    return;
                }
                let expired_generation = self.running_generation.load(Ordering::SeqCst);
                self.expired_generation
                    .store(expired_generation, Ordering::SeqCst);
                self.expired.store(true, Ordering::SeqCst);
                self.running_generation.store(0, Ordering::SeqCst);
                self.set_state(McpConnectionState::NotConnected);
                self.cancel_token().cancel();
                let old = guard.take();
                let weak = self.self_weak.read().unwrap().clone().unwrap_or_default();
                drop(attempts);
                drop(guard);
                // Recovery belongs to the generation, not the request that noticed
                // expiry. It only rediscovers metadata; it never resends a tool call.
                tokio::spawn(async move {
                    if let Some(mut running) = old {
                        let _ = tokio::time::timeout(Duration::from_secs(1), running.close()).await;
                    }
                    if let Some(adapter) = weak.upgrade() {
                        let _guard = adapter.connect_lock.lock().await;
                        if adapter.expired.load(Ordering::SeqCst)
                            && adapter.expired_generation.load(Ordering::SeqCst)
                                == expired_generation
                            && !adapter.is_stopping()
                            // Story 23.11: no automatic re-selection of a managed
                            // credential; the next requested call reconnects.
                            && !adapter.oauth_managed()
                        {
                            if let Err(error) = adapter.connect_locked().await {
                                tracing::warn!(server = %adapter.server_id(), %error, "MCP HTTP rediscovery failed");
                            }
                        }
                    }
                });
            }
        })
    }

    async fn handle_tool_list_changed(&self, generation: u64) {
        // Wait for the authoritative initial list, then serialize every refresh.
        // No debounce drops the trailing edge of a burst.
        let _connect_guard = self.connect_lock.lock().await;
        if let Err(error) = self.refresh_generation(generation).await {
            tracing::warn!(server = %self.server_id(), %error, "Failed to refresh cached tools on list_changed notification");
        }
    }

    async fn start_list_change_subscription(
        &self,
        peer: Peer<RoleClient>,
        generation: u64,
        cancel: CancellationToken,
    ) {
        let supported = peer.peer_info().is_some_and(|info| {
            !info.protocol_version.has_initialize()
                && info
                    .capabilities
                    .tools
                    .as_ref()
                    .is_some_and(|tools| tools.list_changed == Some(true))
        });
        if !supported {
            return;
        }
        let filter = rmcp::model::SubscriptionFilter::builder()
            .tools_list_changed()
            .build();
        let mut subscription = tokio::select! {
            _ = cancel.cancelled() => return,
            result = peer.listen(filter) => match result {
                Ok(subscription) => subscription,
                Err(error) => {
                    tracing::warn!(detail = %safe_service_detail(&error), "MCP tool list subscription failed");
                    return;
                }
            },
        };
        let weak = self.self_weak.read().unwrap().clone().unwrap_or_default();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    result = subscription.next() => match result {
                        Ok(Some(rmcp::model::ServerNotification::ToolListChangedNotification(_))) => {
                            let Some(adapter) = weak.upgrade() else { break };
                            adapter.handle_tool_list_changed(generation).await;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            if !matches!(subscription.end(), Some(rmcp::service::SubscriptionEnd::Lagged { .. })) {
                                break;
                            }
                            let Some(adapter) = weak.upgrade() else { break };
                            let _guard = adapter.connect_lock.lock().await;
                            if cancel.is_cancelled()
                                || adapter.running_generation.load(Ordering::SeqCst) != generation
                            {
                                break;
                            }
                            let filter = rmcp::model::SubscriptionFilter::builder()
                                .tools_list_changed()
                                .build();
                            subscription = tokio::select! {
                                _ = cancel.cancelled() => break,
                                result = peer.listen(filter) => match result {
                                    Ok(subscription) => subscription,
                                    Err(error) => {
                                        tracing::warn!(detail = %safe_service_detail(&error), "MCP tool list resubscription failed");
                                        break;
                                    }
                                },
                            };
                            if let Err(error) = adapter.refresh_generation(generation).await {
                                tracing::warn!(server = %adapter.server_id(), %error, "Failed to refresh MCP tools after subscription lag");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(detail = %safe_service_detail(&error), "MCP tool list subscription ended");
                            break;
                        }
                    }
                }
            }
        });
    }

    pub async fn refresh_cached_tools(&self) -> Result<(), McpError> {
        let generation = self.running_generation.load(Ordering::SeqCst);
        self.refresh_generation(generation).await
    }

    async fn refresh_generation(&self, generation: u64) -> Result<(), McpError> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let running_guard = self.running.lock().await;
        if generation == 0 || self.running_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        let running = running_guard
            .as_ref()
            .ok_or(McpError::TransportClosed("not connected".into()))?;
        let peer = running.peer().clone();
        drop(running_guard);
        let result = peer.list_tools(None).await;

        let tools = match result {
            Ok(list) => {
                #[cfg(feature = "mcp-oauth")]
                if let Err(refusal) = self.reject_reflection(generation, &list) {
                    return Err(McpError::Http {
                        kind: HttpFailureKind::ServerError,
                        local: self.http_local.unwrap_or(false),
                        detail: refusal.to_string(),
                    });
                }
                list.tools
            }
            Err(e) if self.http_local.is_some() => {
                let expired = is_expired_http_session(&e);
                let error = http::classify_service_error(e, self.http_local.expect("HTTP verdict"));
                if expired {
                    self.expire_http_connection(&peer).await;
                }
                return Err(error);
            }
            Err(e) => return Err(safe_service_error(e, true)),
        };
        let running_guard = self.running.lock().await;
        if self.running_generation.load(Ordering::SeqCst) != generation || running_guard.is_none() {
            return Ok(());
        }
        let tools = self.filter_catalog(tools, true);
        let tool_count = tools.len();
        {
            let mut cache = self.cached_tools.write().unwrap();
            *cache = Some(tools);
        }

        if let Some(tx) = &self.event_tx {
            let _ = tx.send(crate::domain::events::AppEvent::McpCatalogChanged {
                server_id: self.spec.id.clone(),
                tool_count,
            });
        }

        Ok(())
    }

    /// Register one spawn attempt's child. SYNCHRONOUS on purpose (C3-R5-01): the
    /// caller holds the freshly spawned child with no `.await` between spawn and
    /// this publication, so an abort can never drop an untracked child. Older
    /// attempts whose leader already exited are pruned; older LIVE attempts are
    /// left tracked (settled at disconnect or shutdown), never awaited here.
    #[cfg(test)]
    fn register_child(&self, generation: u64, handle: ChildHandle) {
        let mut attempts = self.attempts();
        attempts.retain(|(_, existing)| !existing.has_exited());
        attempts.push((generation, Arc::new(handle)));
    }

    /// Test hook: is a task runtime wired?
    #[cfg(test)]
    pub(crate) fn has_task_runtime(&self) -> bool {
        self.task_runtime.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle_client() -> McpClientAdapter {
        McpClientAdapter::new(
            McpServerSpec {
                id: "lifecycle".into(),
                transport: McpTransport::Stdio,
                command: Some("true".into()),
                args: vec![],
                env: Default::default(),
                url: None,
                persistent: false,
                source: crate::domain::models::McpServerSource::Workspace,
            },
            None,
        )
    }

    #[test]
    fn failed_attempt_cancels_only_its_child_token() {
        let client = lifecycle_client();
        let supervisor = client.cancel_token();
        let attempt = supervisor.child_token();
        drop(AttemptGuard {
            client: &client,
            generation: 1,
            token: attempt.clone(),
        });
        assert!(attempt.is_cancelled());
        assert!(!supervisor.is_cancelled());
        supervisor.cancel();
        assert!(supervisor.child_token().is_cancelled());
    }

    #[test]
    fn concurrent_disconnect_fences_remain_until_last_guard_finishes() {
        let client = lifecycle_client();
        let mut first = client.begin_disconnect();
        let mut second = client.begin_disconnect();
        assert!(client.is_stopping());
        first.complete = true;
        drop(first);
        assert!(client.is_stopping());
        second.complete = true;
        drop(second);
        assert!(!client.is_stopping());
        client.begin_shutdown();
        let mut final_disconnect = client.begin_disconnect();
        final_disconnect.complete = true;
        drop(final_disconnect);
        assert!(client.is_stopping());
    }

    #[test]
    fn mixed_catalog_filters_unrepresentable_names_on_initial_and_refresh() {
        fn tool(name: &str) -> Tool {
            let mut tool = Tool::default();
            tool.name = name.to_owned().into();
            tool
        }
        let client = lifecycle_client();
        let initial = client.filter_catalog(
            vec![tool("read_data"), tool(""), tool("group__read")],
            false,
        );
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].name, "read_data");
        *client.cached_tools.write().unwrap() = Some(initial);
        let refreshed = client.filter_catalog(
            vec![tool("read_data"), tool("new_tool"), tool("group__read")],
            true,
        );
        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[0].name, "read_data");
        assert_eq!(refreshed[1].name, "new_tool");
    }

    #[test]
    fn http_rediscovery_quarantines_changed_and_removed_tools_until_reset() {
        fn tool(name: &str, read_only: bool) -> Tool {
            let mut tool = Tool::default();
            tool.name = name.to_owned().into();
            let mut annotations = rmcp::model::ToolAnnotations::default();
            annotations.read_only_hint = Some(read_only);
            tool.annotations = Some(annotations);
            tool
        }
        let spec = McpServerSpec {
            id: "http".into(),
            transport: McpTransport::Http,
            command: None,
            args: vec![],
            env: Default::default(),
            url: Some("http://127.0.0.1:1234/mcp".to_string().into()),
            persistent: false,
            source: crate::domain::models::McpServerSource::Workspace,
        };
        let client = McpClientAdapter::new(spec, None);
        *client.cached_tools.write().unwrap() = Some(vec![
            tool("stable", true),
            tool("changed", true),
            tool("removed", false),
        ]);
        let fresh = client.filter_catalog(vec![tool("stable", true), tool("changed", false)], true);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].name, "stable");
        *client.cached_tools.write().unwrap() = Some(fresh);
        let refreshed = client.filter_catalog(
            vec![
                tool("stable", true),
                tool("changed", false),
                tool("removed", false),
                tool("group__read", false),
            ],
            true,
        );
        assert_eq!(refreshed.len(), 1);
        let reset = client.filter_catalog(
            vec![
                tool("changed", false),
                tool("removed", false),
                tool("group__read", false),
            ],
            false,
        );
        assert_eq!(reset.len(), 2);
    }

    #[test]
    fn peer_errors_keep_code_but_not_peer_payload() {
        let peer_error = rmcp::model::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "sensitive peer message",
            Some(serde_json::json!({"secret": "sensitive peer data"})),
        );
        let init = safe_init_error(rmcp::service::ClientInitializeError::JsonRpcError(
            peer_error.clone(),
        ))
        .to_string();
        let request = safe_service_error(rmcp::service::ServiceError::McpError(peer_error), false)
            .to_string();
        for message in [init, request] {
            assert!(message.contains("-32602"));
            assert!(!message.contains("sensitive"));
        }
        assert!(matches!(
            safe_service_error(
                rmcp::service::ServiceError::Cancelled {
                    reason: Some("secret".into())
                },
                false
            ),
            McpError::Cancelled
        ));
    }

    #[tokio::test]
    async fn test_call_tool_returns_transport_closed_when_not_running() {
        let spec = McpServerSpec {
            id: "test".to_string(),
            transport: McpTransport::Stdio,
            command: Some("true".to_string()),
            args: vec![],
            env: std::collections::BTreeMap::new(),
            url: None,
            persistent: false,
            source: crate::domain::models::McpServerSource::Workspace,
        };
        let client = McpClientAdapter::new(spec, None);
        let result = client
            .call_tool("echo", serde_json::json!({}), CancellationToken::new())
            .await;
        assert!(
            matches!(result, Err(McpError::TransportClosed(_))),
            "should return TransportClosed when not connected, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_weak_pointer_upgrade_failure() {
        let spec = McpServerSpec {
            id: "weak-test".to_string(),
            transport: McpTransport::Stdio,
            command: Some("true".to_string()),
            args: vec![],
            env: std::collections::BTreeMap::new(),
            url: None,
            persistent: false,
            source: crate::domain::models::McpServerSource::Workspace,
        };
        let service = {
            let client = Arc::new(McpClientAdapter::new(spec, None));
            // set_self_weak not called — simulates a bug where the weak ref is never set
            let svc =
                McpClientService::new(Arc::downgrade(&client), false, 1, CancellationToken::new());
            // client is dropped here, so the weak ref becomes dangling
            svc
        };
        // The on_tool_list_changed should handle upgrade failure gracefully.
        // We can't easily construct a NotificationContext without a real Peer,
        // but we verify the service struct can be created with a dangling weak ref.
        assert!(
            service.adapter.upgrade().is_none(),
            "weak ref should fail to upgrade after strong ref dropped"
        );
    }

    #[tokio::test]
    async fn story21_14_an_sse_server_is_refused_with_the_plain_proxy_advice() {
        let spec = McpServerSpec {
            id: "legacy".to_string(),
            transport: McpTransport::Sse,
            command: None,
            args: vec![],
            env: std::collections::BTreeMap::new(),
            url: None,
            persistent: false,
            source: crate::domain::models::McpServerSource::Workspace,
        };
        let reason = "SSE transport is not supported (the MCP spec deprecated it on 2025-03-26). Use a proxy like mcp-proxy, or update the server to Streamable HTTP.";
        let client = McpClientAdapter::new(spec, None);
        let error = client.connect().await.expect_err("sse is refused");
        assert_eq!(
            error.to_string(),
            format!("Unsupported transport: {reason}")
        );
        assert!(
            matches!(client.state(), McpConnectionState::Unsupported { reason: ref r } if r == reason),
            "the state keeps the same text, got {:?}",
            client.state()
        );
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(all(test, unix))]
mod child_generation_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::adapters::mcp::child_handle::pidfd_supported;
    use crate::adapters::mcp::child_handle::{
        ExitState, SignalOutcome, classify_poll, classify_signal,
    };

    /// Capability probe. The pidfd tests need `pidfd_open` (Linux 5.3+); when it
    /// is unavailable they SKIP LOUDLY with this named reason instead of passing
    /// silently or failing for an environment reason.
    #[cfg(target_os = "linux")]
    fn pidfd_or_skip(test: &str) -> bool {
        if pidfd_supported() {
            return true;
        }
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("SKIPPED {test}: pidfd_open unavailable\n").as_bytes(),
        );
        false
    }

    fn dummy() -> McpClientAdapter {
        McpClientAdapter::new(
            McpServerSpec {
                id: "c3-generations".into(),
                transport: McpTransport::Stdio,
                command: Some("unused".into()),
                args: Vec::new(),
                env: Default::default(),
                url: None,
                persistent: false,
                source: crate::domain::models::McpServerSource::Workspace,
            },
            None,
        )
    }

    /// A child spawned exactly as production spawns one (no process group).
    fn sleeper() -> tokio::process::Child {
        let mut cmd = Command::new("sleep");
        cmd.arg("60").kill_on_drop(true);
        cmd.spawn().expect("spawn sleep")
    }

    /// Reap `child` in the background, as the owning transport does.
    fn reap_in_background(mut child: tokio::process::Child) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let _ = child.wait().await;
        })
    }

    /// C3-R5-02: every syscall result maps explicitly; nothing is "gone by default".
    #[test]
    fn syscall_results_map_to_explicit_outcomes() {
        assert_eq!(classify_signal(Ok(())), SignalOutcome::Sent);
        assert_eq!(
            classify_signal(Err(libc::ESRCH)),
            SignalOutcome::NoSuchProcess
        );
        assert_eq!(
            classify_signal(Err(libc::EPERM)),
            SignalOutcome::Failed(libc::EPERM)
        );
        assert_eq!(
            classify_signal(Err(libc::EINVAL)),
            SignalOutcome::Failed(libc::EINVAL)
        );
        assert_eq!(classify_poll(1, true, 0), ExitState::Exited);
        assert_eq!(classify_poll(0, false, 0), ExitState::Running);
        assert_eq!(
            classify_poll(-1, false, libc::EINTR),
            ExitState::Unknown(libc::EINTR)
        );
        assert_eq!(
            classify_poll(1, false, 0),
            ExitState::Unknown(0),
            "POLLERR/POLLNVAL without POLLIN is not a clean exit"
        );
    }

    /// C3-R5-02 end to end (Linux): an injected `EPERM` from `pidfd_send_signal`
    /// is `Unstopped`, never gone: the child is untouched and stays tracked.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_failed_signal_is_unstopped_and_the_child_stays_tracked() {
        if !pidfd_or_skip("a_failed_signal_is_unstopped_and_the_child_stays_tracked") {
            return;
        }
        let client = dummy();
        let mut child = sleeper();
        let pid = child.id().unwrap();
        client.register_child(1, ChildHandle::open_with(pid, true, Some(libc::EPERM)));
        assert_eq!(
            client.force_stop_children(Duration::from_millis(200)).await,
            ChildReap::Unstopped
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the child was not touched"
        );
        assert_eq!(client.live_child_pids().await, vec![pid]);
        child.kill().await.ok();
    }

    /// C3-R3-01: with the pidfd acquisition INJECTED to fail there is no safe
    /// authority, so nothing is signalled and the child is `Unstopped`. (All Unix:
    /// no pidfd is the normal case off Linux.)
    #[tokio::test]
    async fn without_a_pidfd_nothing_is_signalled_and_the_child_is_unstopped() {
        let mut child = sleeper();
        let handle = ChildHandle::open_with(child.id().unwrap(), false, None);
        assert!(!handle.has_mechanism());
        assert_eq!(
            handle.force_stop(Duration::from_millis(200)).await,
            ForceStop::Unstopped
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the child was not touched"
        );
        child.kill().await.ok();
    }

    /// The aggregate keeps an unstoppable child tracked and says so (all Unix).
    #[tokio::test]
    async fn with_no_mechanism_the_child_stays_tracked_as_unstopped() {
        let client = dummy();
        let mut child = sleeper();
        let pid = child.id().unwrap();
        client.register_child(1, ChildHandle::open_with(pid, false, None));
        assert_eq!(
            client.force_stop_children(Duration::from_millis(200)).await,
            ChildReap::Unstopped
        );
        assert!(
            client.attempts().iter().any(|(_, h)| h.pid() == pid),
            "still tracked (it was never observed exited)"
        );
        child.kill().await.ok();
    }

    /// C3-R2-02 + C3-R3-02 (Linux): closing attempt A forgets only A's child; the
    /// newer attempts B and C stay registered and ONE force stop kills both
    /// concurrently under a single shared deadline.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn closing_one_generation_keeps_newer_attempts_and_the_stop_shares_one_deadline() {
        if !pidfd_or_skip(
            "closing_one_generation_keeps_newer_attempts_and_the_stop_shares_one_deadline",
        ) {
            return;
        }
        let client = dummy();
        let a = sleeper();
        let b = sleeper();
        let c = sleeper();
        let (pa, pb, pc) = (a.id().unwrap(), b.id().unwrap(), c.id().unwrap());
        for (generation, pid) in [(1, pa), (2, pb), (3, pc)] {
            client.register_child(generation, ChildHandle::open(pid));
        }
        client.forget_generation(1);
        let mut live = client.live_child_pids().await;
        live.sort_unstable();
        let mut expected = vec![pb, pc];
        expected.sort_unstable();
        assert_eq!(live, expected, "only A's record is gone");

        let (rb, rc) = (reap_in_background(b), reap_in_background(c));
        let started = std::time::Instant::now();
        let outcome = client.force_stop_children(Duration::from_secs(2)).await;
        assert_eq!(outcome, ChildReap::Killed);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "both children stopped well inside one shared bound"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            rb.await.ok();
            rc.await.ok();
        })
        .await
        .expect("both reaped by their owners");
        assert!(client.live_child_pids().await.is_empty());
        let mut a = a;
        assert!(a.try_wait().unwrap().is_none(), "A was not signalled");
        a.kill().await.ok();
    }

    /// Cancellation at the first await after publication must not lose the new
    /// attempt, even while an older generation remains live.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn abort_after_spawn_registration_leaves_new_child_for_shutdown() {
        if !pidfd_or_skip("abort_after_spawn_registration_leaves_new_child_for_shutdown") {
            return;
        }
        let client = Arc::new(dummy());
        let mut older = sleeper();
        client.register_child(1, ChildHandle::open(older.id().unwrap()));
        let mut newer = sleeper();
        let pid = newer.id().unwrap();
        let (published, observed) = tokio::sync::oneshot::channel();
        let task_client = Arc::clone(&client);
        let task = tokio::spawn(async move {
            task_client.register_child(2, ChildHandle::open(pid));
            published.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        observed.await.expect("new attempt published");
        assert!(newer.try_wait().unwrap().is_none(), "new child was alive");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            client.force_stop_children(Duration::from_secs(2)).await,
            ChildReap::Killed
        );
        tokio::time::timeout(Duration::from_secs(2), newer.wait())
            .await
            .expect("new child exited")
            .expect("new child reaped by owner");
        older.wait().await.expect("older child reaped by owner");
    }

    /// C3-R5-01 (Linux): registration is synchronous and publishes the new
    /// attempt FIRST: it never awaits or signals an older live attempt (so an
    /// abort can never drop an untracked child), and it prunes only attempts whose
    /// leader already exited.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn registration_publishes_without_awaiting_and_never_touches_a_live_older_attempt() {
        if !pidfd_or_skip(
            "registration_publishes_without_awaiting_and_never_touches_a_live_older_attempt",
        ) {
            return;
        }
        let client = dummy();
        let mut older_live = sleeper();
        let mut older_dead = sleeper();
        let (pl, pd) = (older_live.id().unwrap(), older_dead.id().unwrap());
        client.register_child(1, ChildHandle::open(pl));
        client.register_child(2, ChildHandle::open(pd));
        older_dead.kill().await.expect("kill");
        older_dead.wait().await.expect("reaped");
        let mut newest = sleeper();
        let pn = newest.id().unwrap();
        // A plain (non-async) call: there is no await point to abort inside.
        client.register_child(3, ChildHandle::open(pn));
        let mut pids: Vec<u32> = client.attempts().iter().map(|(_, h)| h.pid()).collect();
        pids.sort_unstable();
        let mut expected = vec![pl, pn];
        expected.sort_unstable();
        assert_eq!(
            pids, expected,
            "published; the exited attempt pruned; the live one kept"
        );
        assert!(
            older_live.try_wait().unwrap().is_none(),
            "the older live attempt was not signalled by registration"
        );
        older_live.kill().await.ok();
        newest.kill().await.ok();
    }

    /// After a child exits and is reaped by its owner, `force_stop` reports
    /// `AlreadyExited` and signals nothing (Linux).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_force_stop_after_the_child_exited_signals_nothing() {
        if !pidfd_or_skip("a_force_stop_after_the_child_exited_signals_nothing") {
            return;
        }
        let mut child = sleeper();
        let handle = ChildHandle::open(child.id().unwrap());
        child.kill().await.expect("kill");
        child.wait().await.expect("reaped by its owner");
        assert!(handle.has_exited());
        assert_eq!(
            handle.force_stop(Duration::from_secs(1)).await,
            ForceStop::AlreadyExited
        );
    }
}

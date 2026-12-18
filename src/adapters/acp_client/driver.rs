//! The SDK client driver of one external ACP attempt (Story 24.5, ADR-24-5-01 decisions 3-5).
//!
//! The pinned SDK's connection is `!Send` (`Rc`, `LocalSet`), so one dedicated thread per
//! attempt runs a current-thread runtime that owns the SDK connection and the peer's pipes.
//! Everything with host authority stays on the host's runtime: the driver forwards each peer
//! callback as a [`HostCall`] and the host answers it through the [`Broker`]. The driver
//!
//! * negotiates ACP V1 and refuses any other version before a prompt is sent,
//! * advertises only the capabilities the operator's profile grants (permission requests are
//!   always mediated; file and terminal bits are independent and default off),
//! * streams `agent_message_chunk` text to the [`UpdateSink`] as it arrives and reports the
//!   terminal outcome, where only a successful end of turn is success,
//! * fails only its own attempt on any ingress violation, version or protocol failure, peer
//!   exit, cancel, or deadline, and then stops and reaps the peer's whole process group within
//!   the profile's finite teardown bound.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::{Agent as _, Client as _};
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
use tokio_util::sync::CancellationToken;

use super::ingress::{BoundedFrames, IngressLimits, IngressState, IngressStats, ObservedWrite};
use super::launch::StartedPeer;
use super::registry::Grants;

/// The most assistant text kept for the spoke's result.
pub const RESULT_TEXT_CAP: usize = 1 << 20;

/// What the host does for the peer. Implemented by the local authority broker; every method
/// runs on the host's runtime with host authority and never sees a raw peer capability.
#[async_trait]
pub trait Broker: Send + Sync {
    async fn request_permission(
        &self,
        request: acp::RequestPermissionRequest,
    ) -> Result<acp::RequestPermissionResponse, acp::Error>;
    async fn read_text_file(
        &self,
        request: acp::ReadTextFileRequest,
    ) -> Result<acp::ReadTextFileResponse, acp::Error>;
    async fn write_text_file(
        &self,
        request: acp::WriteTextFileRequest,
    ) -> Result<acp::WriteTextFileResponse, acp::Error>;
    async fn create_terminal(
        &self,
        request: acp::CreateTerminalRequest,
    ) -> Result<acp::CreateTerminalResponse, acp::Error>;
    async fn terminal_output(
        &self,
        request: acp::TerminalOutputRequest,
    ) -> Result<acp::TerminalOutputResponse, acp::Error>;
    async fn release_terminal(
        &self,
        request: acp::ReleaseTerminalRequest,
    ) -> Result<acp::ReleaseTerminalResponse, acp::Error>;
    async fn wait_for_terminal_exit(
        &self,
        request: acp::WaitForTerminalExitRequest,
    ) -> Result<acp::WaitForTerminalExitResponse, acp::Error>;
    async fn kill_terminal(
        &self,
        request: acp::KillTerminalRequest,
    ) -> Result<acp::KillTerminalResponse, acp::Error>;
    /// The session id the host's broker serves; every callback must carry it.
    fn bind_session(&self, session: &str);
    /// The attempt is over: refuse new work, settle pending decisions, stop owned processes.
    /// Idempotent.
    /// End the attempt's own resources. `true` only when every terminal was proved stopped.
    async fn close(&self) -> bool;
}

/// Where the peer's streamed text goes (the spoke's own spool).
#[async_trait]
pub trait UpdateSink: Send + Sync {
    async fn text(&self, chunk: &str);
}

/// One callback from the peer, to be answered on the host's runtime.
enum HostCall {
    Permission(
        acp::RequestPermissionRequest,
        oneshot::Sender<Result<acp::RequestPermissionResponse, acp::Error>>,
    ),
    Read(
        acp::ReadTextFileRequest,
        oneshot::Sender<Result<acp::ReadTextFileResponse, acp::Error>>,
    ),
    Write(
        acp::WriteTextFileRequest,
        oneshot::Sender<Result<acp::WriteTextFileResponse, acp::Error>>,
    ),
    CreateTerminal(
        acp::CreateTerminalRequest,
        oneshot::Sender<Result<acp::CreateTerminalResponse, acp::Error>>,
    ),
    TerminalOutput(
        acp::TerminalOutputRequest,
        oneshot::Sender<Result<acp::TerminalOutputResponse, acp::Error>>,
    ),
    Release(
        acp::ReleaseTerminalRequest,
        oneshot::Sender<Result<acp::ReleaseTerminalResponse, acp::Error>>,
    ),
    Wait(
        acp::WaitForTerminalExitRequest,
        oneshot::Sender<Result<acp::WaitForTerminalExitResponse, acp::Error>>,
    ),
    Kill(
        acp::KillTerminalRequest,
        oneshot::Sender<Result<acp::KillTerminalResponse, acp::Error>>,
    ),
}

async fn serve(broker: Arc<dyn Broker>, call: HostCall) {
    match call {
        HostCall::Permission(r, tx) => {
            let _ = tx.send(broker.request_permission(r).await);
        }
        HostCall::Read(r, tx) => {
            let _ = tx.send(broker.read_text_file(r).await);
        }
        HostCall::Write(r, tx) => {
            let _ = tx.send(broker.write_text_file(r).await);
        }
        HostCall::CreateTerminal(r, tx) => {
            let _ = tx.send(broker.create_terminal(r).await);
        }
        HostCall::TerminalOutput(r, tx) => {
            let _ = tx.send(broker.terminal_output(r).await);
        }
        HostCall::Release(r, tx) => {
            let _ = tx.send(broker.release_terminal(r).await);
        }
        HostCall::Wait(r, tx) => {
            let _ = tx.send(broker.wait_for_terminal_exit(r).await);
        }
        HostCall::Kill(r, tx) => {
            let _ = tx.send(broker.kill_terminal(r).await);
        }
    }
}

/// One `session/update` as the consumer sees it. Exactly one is queued per admitted
/// notification, so the consumer's delivery returns exactly one credit.
enum Update {
    Text(String),
    Other,
}

/// The peer-facing `Client`: forwards to the host; advertises and honours only what the
/// profile grants.
struct PeerClient {
    grants: Grants,
    calls: mpsc::UnboundedSender<HostCall>,
    updates: mpsc::Sender<Update>,
    handled: Arc<AtomicU64>,
}

impl PeerClient {
    async fn forward<T>(
        &self,
        call: impl FnOnce(oneshot::Sender<Result<T, acp::Error>>) -> HostCall,
    ) -> Result<T, acp::Error> {
        let (tx, rx) = oneshot::channel();
        self.calls
            .send(call(tx))
            .map_err(|_| acp::Error::internal_error())?;
        rx.await.map_err(|_| acp::Error::internal_error())?
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Client for PeerClient {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        self.forward(|tx| HostCall::Permission(args, tx)).await
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        let update = match args.update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                acp::ContentBlock::Text(text) => Update::Text(text.text),
                _ => Update::Other,
            },
            _ => Update::Other,
        };
        // Queued before it is counted as handled; the bounded queue plus the notification
        // credits bound how many can be waiting.
        let _ = self.updates.send(update).await;
        self.handled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn read_text_file(
        &self,
        args: acp::ReadTextFileRequest,
    ) -> acp::Result<acp::ReadTextFileResponse> {
        if !self.grants.fs_read {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::Read(args, tx)).await
    }

    async fn write_text_file(
        &self,
        args: acp::WriteTextFileRequest,
    ) -> acp::Result<acp::WriteTextFileResponse> {
        if !self.grants.fs_write {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::Write(args, tx)).await
    }

    async fn create_terminal(
        &self,
        args: acp::CreateTerminalRequest,
    ) -> acp::Result<acp::CreateTerminalResponse> {
        if !self.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::CreateTerminal(args, tx)).await
    }

    async fn terminal_output(
        &self,
        args: acp::TerminalOutputRequest,
    ) -> acp::Result<acp::TerminalOutputResponse> {
        if !self.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::TerminalOutput(args, tx)).await
    }

    async fn release_terminal(
        &self,
        args: acp::ReleaseTerminalRequest,
    ) -> acp::Result<acp::ReleaseTerminalResponse> {
        if !self.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::Release(args, tx)).await
    }

    async fn wait_for_terminal_exit(
        &self,
        args: acp::WaitForTerminalExitRequest,
    ) -> acp::Result<acp::WaitForTerminalExitResponse> {
        if !self.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::Wait(args, tx)).await
    }

    async fn kill_terminal(
        &self,
        args: acp::KillTerminalRequest,
    ) -> acp::Result<acp::KillTerminalResponse> {
        if !self.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        self.forward(|tx| HostCall::Kill(args, tx)).await
    }

    // Extension requests and notifications are not part of this client: nothing is routed.
    async fn ext_method(&self, _args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        Err(acp::Error::method_not_found())
    }

    async fn ext_notification(&self, _args: acp::ExtNotification) -> acp::Result<()> {
        Ok(())
    }
}

/// Everything one attempt needs from its caller.
pub struct AttemptInput {
    pub prompt: String,
    /// Absolute path handed to `session/new` as the session's working directory (the spoke's
    /// brokered workspace; the peer cannot open it, only ask the broker about it).
    pub cwd: std::path::PathBuf,
    pub grants: Grants,
    pub limits: IngressLimits,
    /// Wall-clock allowance of the whole attempt.
    pub deadline: Duration,
    /// Cancel (or deadline) to reaped, at most.
    pub teardown: Duration,
    /// Fixture-only: report the stop as unproved.
    #[cfg(feature = "test-acp-fixture")]
    pub inject_stop_failure: bool,
}

/// Why an attempt did not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The peer does not speak ACP V1 (or answered `initialize` with an error).
    Negotiation,
    /// The peer broke an ingress limit or sent a frame that is not JSON-RPC.
    Violation(super::ingress::Violation),
    /// The peer answered a request with an error or an undecodable reply.
    Protocol,
    /// The peer ended or disconnected before its turn ended.
    PeerExited,
    /// The peer's group could not be proved gone within the teardown bound.
    ContainmentUnproved,
    /// The driver thread could not run.
    Internal,
}

/// How an attempt ended. `EndTurn` is the only success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptEnd {
    EndTurn,
    /// The peer refused, hit a limit or reported cancellation: not a success.
    Stopped(acp::StopReason),
    Failed(FailureKind),
    /// The operator (or the wave, or revoked authority) cancelled the attempt.
    Cancelled,
    TimedOut,
}

/// What the attempt left behind.
#[derive(Debug)]
pub struct AttemptReport {
    pub end: AttemptEnd,
    /// The assistant text the peer streamed (bounded by [`RESULT_TEXT_CAP`]).
    pub text: String,
    pub text_truncated: bool,
    pub ingress: IngressStats,
}

fn text_of(update: Update, into: &mut String, truncated: &mut bool) -> Option<String> {
    let Update::Text(text) = update else {
        return None;
    };
    let room = RESULT_TEXT_CAP.saturating_sub(into.len());
    if text.len() <= room {
        into.push_str(&text);
    } else {
        *truncated = true;
        let mut cut = room;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        into.push_str(&text[..cut]);
    }
    Some(text)
}

/// Drive `peer` through one prompt, then stop and reap it. Always stops the peer.
pub async fn run_attempt(
    peer: StartedPeer,
    input: AttemptInput,
    broker: Arc<dyn Broker>,
    sink: Arc<dyn UpdateSink>,
    cancel: CancellationToken,
) -> AttemptReport {
    let StartedPeer {
        process,
        stdin,
        stdout,
        ..
    } = peer;
    let state = IngressState::new(input.limits);
    let (calls_tx, mut calls_rx) = mpsc::unbounded_channel::<HostCall>();
    let (updates_tx, mut updates_rx) = mpsc::channel::<Update>(input.limits.notifications.max(1));
    let (done_tx, mut done_rx) = oneshot::channel::<Result<DriverEnd, FailureKind>>();
    let (session_tx, mut session_rx) = oneshot::channel::<String>();
    let driver_cancel = CancellationToken::new();
    let handled = Arc::new(AtomicU64::new(0));

    let (Ok(stdin_fd), Ok(stdout_fd)) = (stdin.into_owned_fd(), stdout.into_owned_fd()) else {
        let _ = process.stop(input.teardown).await;
        broker.close().await;
        return AttemptReport {
            end: AttemptEnd::Failed(FailureKind::Internal),
            text: String::new(),
            text_truncated: false,
            ingress: state.stats(),
        };
    };
    let thread_input = DriverInput {
        prompt: input.prompt.clone(),
        cwd: input.cwd.clone(),
        grants: input.grants,
        teardown: input.teardown,
    };
    let (thread_state, thread_cancel, thread_handled) =
        (state.clone(), driver_cancel.clone(), handled.clone());
    let spawned = std::thread::Builder::new()
        .name("acp-client".into())
        .spawn(move || {
            let result = drive(
                stdin_fd,
                stdout_fd,
                thread_input,
                thread_state,
                calls_tx,
                updates_tx,
                thread_cancel,
                thread_handled,
                session_tx,
            );
            let _ = done_tx.send(result);
        });
    if spawned.is_err() {
        let _ = process.stop(input.teardown).await;
        broker.close().await;
        return AttemptReport {
            end: AttemptEnd::Failed(FailureKind::Internal),
            text: String::new(),
            text_truncated: false,
            ingress: state.stats(),
        };
    }

    let mut text = String::new();
    let mut truncated = false;
    let mut calls: FuturesUnordered<futures::future::BoxFuture<'static, ()>> =
        FuturesUnordered::new();
    let deadline = tokio::time::Instant::now() + input.deadline;
    let mut cancel_seen = false;
    let mut session_bound = false;
    let mut timed_out = false;
    let mut teardown_by: Option<tokio::time::Instant> = None;
    let mut terminals_unproved = false;
    let mut driver_result: Option<Result<DriverEnd, FailureKind>> = None;
    loop {
        let teardown_wait = async {
            match teardown_by {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Ok(session) = &mut session_rx, if !session_bound => {
                session_bound = true;
                broker.bind_session(&session);
            }
            done = &mut done_rx => {
                driver_result = Some(done.unwrap_or(Err(FailureKind::Internal)));
                break;
            }
            _ = cancel.cancelled(), if !cancel_seen => {
                cancel_seen = true;
                teardown_by = Some(tokio::time::Instant::now() + input.teardown);
                driver_cancel.cancel();
                terminals_unproved |= !matches!(
                    tokio::time::timeout(input.teardown, broker.close()).await,
                    Ok(true)
                );
            }
            _ = tokio::time::sleep_until(deadline), if !timed_out && !cancel_seen => {
                timed_out = true;
                teardown_by = Some(tokio::time::Instant::now() + input.teardown);
                driver_cancel.cancel();
                terminals_unproved |= !matches!(
                    tokio::time::timeout(input.teardown, broker.close()).await,
                    Ok(true)
                );
            }
            _ = teardown_wait => break,
            Some(update) = updates_rx.recv() => {
                if let Some(chunk) = text_of(update, &mut text, &mut truncated) {
                    sink.text(&chunk).await;
                }
                state.notification_delivered();
            }
            Some(call) = calls_rx.recv() => {
                calls.push(Box::pin(serve(broker.clone(), call)));
            }
            Some(()) = calls.next(), if !calls.is_empty() => {}
        }
    }
    // The last updates the peer streamed before its reply are delivered before the end.
    while let Ok(update) = updates_rx.try_recv() {
        if let Some(chunk) = text_of(update, &mut text, &mut truncated) {
            sink.text(&chunk).await;
        }
        state.notification_delivered();
    }
    drop(calls);
    terminals_unproved |= !broker.close().await;
    // A terminal whose command could not be proved stopped is as unproved as the peer.
    let contained = process.stop(input.teardown).await.is_ok() && !terminals_unproved;
    #[cfg(feature = "test-acp-fixture")]
    let contained = contained && !input.inject_stop_failure;
    // A peer that could not be proved gone is never reported as an orderly cancel or timeout.
    let end = if !contained {
        AttemptEnd::Failed(FailureKind::ContainmentUnproved)
    } else if cancel_seen {
        AttemptEnd::Cancelled
    } else if timed_out {
        AttemptEnd::TimedOut
    } else if let Some(violation) = state.violation() {
        AttemptEnd::Failed(FailureKind::Violation(violation))
    } else {
        match driver_result {
            Some(Ok(DriverEnd::Stop(acp::StopReason::EndTurn))) => AttemptEnd::EndTurn,
            Some(Ok(DriverEnd::Stop(other))) => AttemptEnd::Stopped(other),
            Some(Err(kind)) => AttemptEnd::Failed(kind),
            None => AttemptEnd::Failed(FailureKind::PeerExited),
        }
    };
    AttemptReport {
        end,
        text,
        text_truncated: truncated,
        ingress: state.stats(),
    }
}

struct DriverInput {
    prompt: String,
    cwd: std::path::PathBuf,
    grants: Grants,
    teardown: Duration,
}

enum DriverEnd {
    Stop(acp::StopReason),
}

#[allow(clippy::too_many_arguments)]
fn drive(
    stdin_fd: std::os::fd::OwnedFd,
    stdout_fd: std::os::fd::OwnedFd,
    input: DriverInput,
    state: Arc<IngressState>,
    calls: mpsc::UnboundedSender<HostCall>,
    updates: mpsc::Sender<Update>,
    cancel: CancellationToken,
    handled: Arc<AtomicU64>,
    session_tx: oneshot::Sender<String>,
) -> Result<DriverEnd, FailureKind> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| FailureKind::Internal)?;
    let local = tokio::task::LocalSet::new();
    runtime.block_on(local.run_until(async move {
        use tokio::net::unix::pipe;
        let writer = pipe::Sender::from_owned_fd(stdin_fd).map_err(|_| FailureKind::Internal)?;
        let reader = pipe::Receiver::from_owned_fd(stdout_fd).map_err(|_| FailureKind::Internal)?;
        let outgoing = ObservedWrite::new(writer.compat_write(), state.clone());
        let incoming = BoundedFrames::new(reader.compat(), state.clone());
        let client = PeerClient {
            grants: input.grants,
            calls,
            updates,
            handled: handled.clone(),
        };
        let (conn, io_task) = acp::ClientSideConnection::new(client, outgoing, incoming, |fut| {
            tokio::task::spawn_local(fut);
        });
        let mut io = tokio::task::spawn_local(io_task);
        let exchange = exchange(&conn, &input, &state, &cancel, &handled, session_tx);
        tokio::pin!(exchange);
        tokio::select! {
            result = &mut exchange => result,
            _ = &mut io => {
                // The connection ended under a pending request.
                match state.violation() {
                    Some(v) => Err(FailureKind::Violation(v)),
                    None => Err(FailureKind::PeerExited),
                }
            }
        }
    }))
}

async fn exchange(
    conn: &acp::ClientSideConnection,
    input: &DriverInput,
    state: &Arc<IngressState>,
    cancel: &CancellationToken,
    handled: &Arc<AtomicU64>,
    session_tx: oneshot::Sender<String>,
) -> Result<DriverEnd, FailureKind> {
    let capabilities = acp::ClientCapabilities::new()
        .fs(acp::FileSystemCapabilities::new()
            .read_text_file(input.grants.fs_read)
            .write_text_file(input.grants.fs_write))
        .terminal(input.grants.terminal);
    let init = conn
        .initialize(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(acp::Implementation::new(
                    "rustain",
                    env!("CARGO_PKG_VERSION"),
                )),
        )
        .await
        .map_err(|_| FailureKind::Negotiation)?;
    if init.protocol_version != acp::ProtocolVersion::V1 {
        return Err(FailureKind::Negotiation);
    }
    let session = conn
        .new_session(acp::NewSessionRequest::new(input.cwd.clone()))
        .await
        .map_err(|_| FailureKind::Protocol)?;
    let session_id = session.session_id.clone();
    let _ = session_tx.send(session_id.0.to_string());
    let prompt = conn.prompt(acp::PromptRequest::new(
        session_id.clone(),
        vec![acp::ContentBlock::from(input.prompt.clone())],
    ));
    tokio::pin!(prompt);
    let mut cancelled_at: Option<tokio::time::Instant> = None;
    let reply = loop {
        let teardown = async {
            match cancelled_at {
                Some(at) => tokio::time::sleep_until(at + input.teardown).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = &mut prompt => break result,
            _ = cancel.cancelled(), if cancelled_at.is_none() => {
                let _ = conn.cancel(acp::CancelNotification::new(session_id.clone())).await;
                cancelled_at = Some(tokio::time::Instant::now());
            }
            _ = teardown => return Err(FailureKind::PeerExited),
        }
    };
    let response = reply.map_err(|_| FailureKind::Protocol)?;
    // Updates the peer streamed before its reply may still be waiting in the SDK's dispatch
    // queue: wait (bounded) until every admitted notification reached the host.
    let settle_by = tokio::time::Instant::now() + Duration::from_secs(2);
    while handled.load(Ordering::SeqCst) < state.stats().notifications_admitted
        && tokio::time::Instant::now() < settle_by
    {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(DriverEnd::Stop(response.stop_reason))
}

//! The daemon's mesh listener: serves the read-only `status` exchange.
//!
//! Admission order is fixed and each step precedes the next:
//!
//! 1. **Permit.** Immediately after `accept`, a shared permit is tried (16 per
//!    daemon). At capacity the socket is closed on the spot: no task, no
//!    handshake state, no bytes written, no per-connection log, only a counter.
//! 2. **Kernel credentials.** `SO_PEERCRED` must name this daemon's effective
//!    UID, before anything is read or written. Another UID is dropped silently.
//! 3. **Bounded request.** One frame within the one-second handshake deadline;
//!    any unknown version, operation or field closes the socket unanswered.
//! 4. **Signed reply.** Selector, state and a signature binding the client's
//!    fresh nonce. The operation carries no content, wake or lease.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::HANDSHAKE_DEADLINE;
use super::fsx;
use super::registry::Incarnation;
use super::wire::{self, Hello, OP_STATUS, SessionState, StatusReply, VERSION};

/// The live fact discovery serves: the daemon's actual turn owner.
#[async_trait]
pub trait StatusSource: Send + Sync + 'static {
    async fn state(&self) -> SessionState;
}

/// Counters the load witness reads; they hold no per-connection data.
#[derive(Default)]
pub struct MeshStats {
    active: AtomicUsize,
    high_water: AtomicUsize,
    refused: AtomicU64,
}

impl MeshStats {
    /// Handlers running now.
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Most handlers that ever ran at once.
    pub fn high_water(&self) -> usize {
        self.high_water.load(Ordering::Acquire)
    }

    /// Connections closed at accept because the permit pool was empty.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Acquire)
    }
}

/// Returns the handler count when its handler ends, on every exit path.
struct ActiveHandler(Arc<MeshStats>);

impl Drop for ActiveHandler {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The two admission parameters production fixes and a witness may vary.
#[derive(Debug, Clone, Copy)]
pub struct MeshConfig {
    /// The UID the kernel credentials must name. Production: the daemon's
    /// effective UID.
    pub expected_uid: u32,
    /// Deadline for one whole handshake. Production: [`HANDSHAKE_DEADLINE`].
    pub handshake_deadline: std::time::Duration,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            expected_uid: fsx::euid(),
            handshake_deadline: HANDSHAKE_DEADLINE,
        }
    }
}

/// A running mesh listener.
pub struct MeshListener {
    task: Option<JoinHandle<()>>,
    stats: Arc<MeshStats>,
    cancel: CancellationToken,
}

impl MeshListener {
    /// Serve `listener` until [`Self::shutdown`]. `permits` is the daemon-wide
    /// handler pool: pass one pool to every listener the daemon runs.
    pub fn spawn(
        listener: UnixListener,
        incarnation: Arc<Incarnation>,
        source: Arc<dyn StatusSource>,
        permits: Arc<Semaphore>,
    ) -> Self {
        Self::spawn_with(
            listener,
            MeshConfig::default(),
            incarnation,
            source,
            permits,
        )
    }

    /// [`Self::spawn`] with explicit admission parameters. Production passes the
    /// defaults; a witness passes another UID to drive the production admission
    /// code against a foreign credential, or a longer deadline to hold handlers.
    pub fn spawn_with(
        listener: UnixListener,
        config: MeshConfig,
        incarnation: Arc<Incarnation>,
        source: Arc<dyn StatusSource>,
        permits: Arc<Semaphore>,
    ) -> Self {
        let stats = Arc::new(MeshStats::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(accept_loop(
            listener,
            config,
            incarnation,
            source,
            permits,
            stats.clone(),
            cancel.clone(),
        ));
        Self {
            task: Some(task),
            stats,
            cancel,
        }
    }

    pub fn stats(&self) -> Arc<MeshStats> {
        self.stats.clone()
    }

    /// Stop accepting without waiting.
    pub fn stop(&mut self) {
        self.cancel.cancel();
    }

    /// Stop accepting and wait for the accept loop. In-flight handlers hold their
    /// own permit and end at the handshake deadline at the latest.
    pub async fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for MeshListener {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn accept_loop(
    listener: UnixListener,
    config: MeshConfig,
    incarnation: Arc<Incarnation>,
    source: Arc<dyn StatusSource>,
    permits: Arc<Semaphore>,
    stats: Arc<MeshStats>,
    cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            () = cancel.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(_) => {
                // Descriptor exhaustion and the like: back off, never spin.
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
                continue;
            }
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            stats.refused.fetch_add(1, Ordering::AcqRel);
            drop(stream);
            continue;
        };
        let now = stats.active.fetch_add(1, Ordering::AcqRel) + 1;
        stats.high_water.fetch_max(now, Ordering::AcqRel);
        let handler = ActiveHandler(stats.clone());
        let incarnation = incarnation.clone();
        let source = source.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _handler = handler;
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = tokio::time::timeout(
                    config.handshake_deadline,
                    serve_status(stream, config.expected_uid, &incarnation, source.as_ref()),
                ) => {}
            }
        });
    }
}

/// One handshake. Returns without writing anything on every refusal.
async fn serve_status(
    mut stream: UnixStream,
    expected_uid: u32,
    incarnation: &Incarnation,
    source: &dyn StatusSource,
) {
    // Kernel credentials of the connected peer precede any metadata.
    match stream.peer_cred() {
        Ok(credentials) if credentials.uid() == expected_uid => {}
        _ => return,
    }
    let Ok(body) = wire::read_frame(&mut stream).await else {
        return;
    };
    let Ok(hello) = serde_json::from_slice::<Hello>(&body) else {
        return;
    };
    if hello.v != VERSION || hello.op != OP_STATUS {
        return;
    }
    let Some(nonce) = wire::decode_hex::<32>(&hello.nonce) else {
        return;
    };
    let state = source.state().await;
    let selector = incarnation.selector();
    let signature = incarnation.sign(&wire::challenge(&nonce, &selector, state));
    let reply = StatusReply {
        v: VERSION,
        selector,
        state: state.as_str().to_owned(),
        sig: hex::encode(signature),
    };
    let Ok(reply) = serde_json::to_vec(&reply) else {
        return;
    };
    let _ = wire::write_frame(&mut stream, &reply).await;
}

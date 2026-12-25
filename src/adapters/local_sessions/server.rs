//! The daemon's mesh listener: serves `status`, and with an inbox `content` and
//! `receipt`.
//!
//! Admission order is fixed and each step precedes the next:
//!
//! 1. **Permit.** Immediately after `accept`, a shared permit is tried (16 per
//!    daemon). At capacity the socket is closed on the spot: no task, no
//!    handshake state, no bytes written, no per-connection log, only a counter.
//! 2. **Kernel credentials.** `SO_PEERCRED` must name this daemon's effective
//!    UID, before anything is read or written. Another UID is dropped silently.
//! 3. **Bounded request.** One frame within the one-second deadline that covers
//!    the whole exchange; any unknown version, operation or field closes the
//!    socket unanswered. Without an inbox `content` and `receipt` are unknown.
//! 4. **`status`:** selector, state and a signature binding the client's fresh
//!    nonce. The operation carries no content, wake or lease.
//! 5. **`content` and `receipt`:** the listener opens the initiator's own
//!    registration, requires its PID to equal the socket's kernel PID, proves
//!    itself, and reads the initiator's proof and then its one frame only after
//!    the proof verified against the key pinned from that registration. Identity
//!    reaches the inbox only from the opened registration, never from a frame.

use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use ed25519_dalek::Signature;
use rand_core::{OsRng, RngCore};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::HANDSHAKE_DEADLINE;
use super::fsx;
use super::registry::{self, Incarnation};
use super::wire::{
    self, Binding, Challenge, ContentAnswer, ContentFrame, EXCHANGE_VERSION, ExchangeHello, Head,
    Hello, OP_STATUS, Operation, Proof, ReceiptAnswer, ReceiptFrame, SessionState, StatusReply,
    VERSION,
};
use crate::domain::models::conversation_delivery::{LocalPrincipal, SessionIncarnation};

/// The live fact discovery serves: the daemon's actual turn owner.
#[async_trait]
pub trait StatusSource: Send + Sync + 'static {
    async fn state(&self) -> SessionState;
}

/// A sender as its own registration proves it: the scope and selector come from
/// the opened registry entry, never from a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSession {
    pub scope: LocalPrincipal,
    pub selector: String,
}

/// Where verified daemon-to-daemon frames go: the daemon's one conversation
/// receiver. Reached only after both proofs and the frame's signature.
#[async_trait]
pub trait MeshInbox: Send + Sync + 'static {
    async fn content(&self, from: VerifiedSession, frame: ContentFrame) -> ContentAnswer;
    /// Whether the receipt was accepted.
    async fn receipt(&self, from: VerifiedSession, frame: ReceiptFrame) -> bool;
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
    /// handler pool: pass one pool to every listener the daemon runs. `registry`
    /// is the verified registry root the initiators' registrations are opened
    /// in. With no `inbox`, `content` and `receipt` close unanswered.
    pub fn spawn(
        listener: UnixListener,
        incarnation: Arc<Incarnation>,
        source: Arc<dyn StatusSource>,
        inbox: Option<Arc<dyn MeshInbox>>,
        registry: Arc<File>,
        permits: Arc<Semaphore>,
    ) -> Self {
        Self::spawn_with(
            listener,
            MeshConfig::default(),
            incarnation,
            source,
            inbox,
            registry,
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
        inbox: Option<Arc<dyn MeshInbox>>,
        registry: Arc<File>,
        permits: Arc<Semaphore>,
    ) -> Self {
        let stats = Arc::new(MeshStats::default());
        let cancel = CancellationToken::new();
        let context = Arc::new(Context {
            config,
            incarnation,
            source,
            inbox,
            registry,
        });
        let task = tokio::spawn(accept_loop(
            listener,
            context,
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

/// What every handler of one listener shares.
struct Context {
    config: MeshConfig,
    incarnation: Arc<Incarnation>,
    source: Arc<dyn StatusSource>,
    inbox: Option<Arc<dyn MeshInbox>>,
    registry: Arc<File>,
}

async fn accept_loop(
    listener: UnixListener,
    context: Arc<Context>,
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
        let context = context.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _handler = handler;
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = tokio::time::timeout(context.config.handshake_deadline, serve(stream, &context)) => {}
            }
        });
    }
}

/// One connection. Returns without writing anything on every refusal.
async fn serve(mut stream: UnixStream, context: &Context) {
    // Kernel credentials of the connected peer precede any metadata.
    let credentials = match stream.peer_cred() {
        Ok(credentials) if credentials.uid() == context.config.expected_uid => credentials,
        _ => return,
    };
    let Ok(body) = wire::read_frame(&mut stream).await else {
        return;
    };
    let Ok(head) = serde_json::from_slice::<Head>(&body) else {
        return;
    };
    if head.v == VERSION && head.op == OP_STATUS {
        serve_status(stream, &body, context).await;
        return;
    }
    let (EXCHANGE_VERSION, Some(op), Some(inbox)) =
        (head.v, Operation::parse(&head.op), context.inbox.as_deref())
    else {
        return;
    };
    serve_exchange(stream, credentials.pid(), op, &body, context, inbox).await;
}

async fn serve_status(mut stream: UnixStream, body: &[u8], context: &Context) {
    let Ok(hello) = serde_json::from_slice::<Hello>(body) else {
        return;
    };
    let Some(nonce) = wire::decode_hex::<32>(&hello.nonce) else {
        return;
    };
    let state = context.source.state().await;
    let selector = context.incarnation.selector();
    let signature = context
        .incarnation
        .sign(&wire::challenge(&nonce, &selector, state));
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

/// `content` or `receipt`. The order is the protocol: the initiator's registration
/// and PID, our proof, the initiator's proof, and only then its one frame, whose
/// signature is checked before the inbox sees it.
async fn serve_exchange(
    mut stream: UnixStream,
    peer_pid: Option<i32>,
    op: Operation,
    body: &[u8],
    context: &Context,
    inbox: &dyn MeshInbox,
) {
    let Ok(hello) = serde_json::from_slice::<ExchangeHello>(body) else {
        return;
    };
    let own = context.incarnation.selector();
    let Some(initiator_nonce) = wire::decode_hex::<32>(&hello.nonce) else {
        return;
    };
    let Some(from) = wire::decode_hex::<16>(&hello.from) else {
        return;
    };
    if hello.to != own || hello.from == own {
        return;
    }
    // Identity comes from the registration this selector names, opened through
    // the held registry; the socket's kernel PID must be the one it pinned.
    let Ok(entry) = registry::open_entry(&context.registry, &hello.from) else {
        return;
    };
    if peer_pid != i32::try_from(entry.pid).ok() {
        return;
    }

    let mut responder_nonce = [0u8; 32];
    OsRng.fill_bytes(&mut responder_nonce);
    let binding = Binding {
        op,
        initiator: &hello.from,
        responder: &own,
        initiator_nonce: &initiator_nonce,
        responder_nonce: &responder_nonce,
    };
    let challenge = Challenge {
        nonce: hex::encode(responder_nonce),
        sig: hex::encode(context.incarnation.sign(&binding.responder_proof())),
    };
    let Ok(challenge) = serde_json::to_vec(&challenge) else {
        return;
    };
    if wire::write_frame(&mut stream, &challenge).await.is_err() {
        return;
    }

    // The initiator's proof comes first, within the small cap, so that the larger
    // content frame is read only from a proven peer.
    let Ok(proof) = wire::read_frame(&mut stream).await else {
        return;
    };
    let verified = serde_json::from_slice::<Proof>(&proof)
        .ok()
        .and_then(|proof| wire::decode_hex::<64>(&proof.sig))
        .is_some_and(|sig| {
            entry
                .key
                .verify_strict(&binding.initiator_proof(), &Signature::from_bytes(&sig))
                .is_ok()
        });
    if !verified {
        return;
    }

    let Ok(sealed) = wire::read_frame_within(&mut stream, op.frame_limit()).await else {
        return;
    };
    let Some((signature, frame)) = wire::unseal(&sealed) else {
        return;
    };
    if entry
        .key
        .verify_strict(&binding.frame(frame), &Signature::from_bytes(&signature))
        .is_err()
    {
        return;
    }

    let session = VerifiedSession {
        scope: entry.scope.clone(),
        selector: hello.from.clone(),
    };
    let (from, to) = (
        SessionIncarnation::from_bytes(from),
        context.incarnation.session(),
    );
    let answer = match op {
        Operation::Content => {
            let Some(frame) = wire::decode_addressed::<ContentFrame>(frame, from, to) else {
                return;
            };
            serde_json::to_vec(&inbox.content(session, frame).await)
        }
        Operation::Receipt => {
            let Some(frame) = wire::decode_addressed::<ReceiptFrame>(frame, from, to) else {
                return;
            };
            let accepted = inbox.receipt(session, frame).await;
            serde_json::to_vec(&ReceiptAnswer { accepted })
        }
    };
    let Ok(answer) = answer else {
        return;
    };
    let signature = context.incarnation.sign(&binding.answer(&answer));
    let _ = wire::write_frame(&mut stream, &wire::seal(&signature, &answer)).await;
}

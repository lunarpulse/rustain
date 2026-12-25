//! Story 27.1 slice 2d witnesses: `content` and `receipt` between daemons, over
//! real Unix sockets, through the production listener and client. Only the
//! inbox is a recorder; every refusal is read from what the recorder never saw
//! and from the bytes that did or did not cross the socket.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::exchange::{self, NotWritten, Outcome};
use super::lister;
use super::registry::{self, Incarnation, Publication};
use super::server::{MeshConfig, MeshInbox, MeshListener, StatusSource, VerifiedSession};
use super::wire::{
    self, Binding, Challenge, ContentAnswer, ContentFrame, EXCHANGE_VERSION, ExchangeHello,
    FrameIntent, Operation, ParentRef, Proof, ReceiptFrame, SessionState,
};
use super::{MAX_CONTENT_FRAME_BYTES, MAX_FRAME_BYTES, MAX_MESH_HANDLERS, fsx};
use crate::domain::models::conversation_delivery::{
    DeliveryMode, DeliveryReceipt, LocalPrincipal, MessageId, ThreadId,
};

struct Idle;

#[async_trait]
impl StatusSource for Idle {
    async fn state(&self) -> SessionState {
        SessionState::Idle
    }
}

/// An inbox that remembers what reached it and accepts everything.
#[derive(Default)]
struct Recorder {
    content: Mutex<Vec<(VerifiedSession, ContentFrame)>>,
    receipts: Mutex<Vec<(VerifiedSession, ReceiptFrame)>>,
}

impl Recorder {
    fn content_count(&self) -> usize {
        self.content.lock().len()
    }

    fn receipt_count(&self) -> usize {
        self.receipts.lock().len()
    }
}

#[async_trait]
impl MeshInbox for Recorder {
    async fn content(&self, from: VerifiedSession, frame: ContentFrame) -> ContentAnswer {
        self.content.lock().push((from, frame));
        ContentAnswer {
            receipt: DeliveryReceipt::Queued,
        }
    }

    async fn receipt(&self, from: VerifiedSession, frame: ReceiptFrame) -> bool {
        self.receipts.lock().push((from, frame));
        true
    }
}

fn scope_of(byte: u8) -> LocalPrincipal {
    LocalPrincipal::parse(format!("session-{}", hex::encode([byte; 16]))).unwrap()
}

/// How one test daemon differs from a healthy one.
struct Spec {
    config: MeshConfig,
    pid: u32,
    inbox: bool,
    /// Serve with another key than the one the registration pins.
    impostor: bool,
    scope_byte: u8,
}

impl Spec {
    fn new(scope_byte: u8) -> Self {
        Self {
            config: MeshConfig::default(),
            pid: std::process::id(),
            inbox: true,
            impostor: false,
            scope_byte,
        }
    }
}

/// One published daemon built from the production registry and listener.
struct Peer {
    incarnation: Arc<Incarnation>,
    publication: Publication,
    mesh: MeshListener,
    inbox: Arc<Recorder>,
    registry: File,
    dir: PathBuf,
}

impl Peer {
    async fn start(base: &Path, scope_byte: u8) -> Self {
        Self::start_with(base, Spec::new(scope_byte)).await
    }

    async fn start_with(base: &Path, spec: Spec) -> Self {
        let incarnation = Arc::new(Incarnation::new());
        let (publication, listener) = Publication::create(base, &incarnation).expect("create");
        let inbox = Arc::new(Recorder::default());
        let served = if spec.impostor {
            Arc::new(incarnation.impostor_of())
        } else {
            incarnation.clone()
        };
        let mesh = MeshListener::spawn_with(
            listener,
            spec.config,
            served,
            Arc::new(Idle),
            spec.inbox.then(|| inbox.clone() as Arc<dyn MeshInbox>),
            Arc::new(publication.registry_root().expect("root")),
            Arc::new(Semaphore::new(MAX_MESH_HANDLERS)),
        );
        publication
            .publish(&incarnation, spec.pid, &scope_of(spec.scope_byte))
            .expect("publish");
        let registry = publication.registry_root().expect("root");
        let dir = base.join(format!("s-{}", incarnation.selector()));
        Self {
            incarnation,
            publication,
            mesh,
            inbox,
            registry,
            dir,
        }
    }

    fn selector(&self) -> String {
        self.incarnation.selector()
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("mesh.sock")
    }

    async fn exit(mut self) {
        self.publication.withdraw();
        self.mesh.shutdown().await;
    }
}

fn base() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("rustain").join("sessions");
    (tmp, base)
}

fn content(from: &Incarnation, to: &Incarnation, text: &str) -> ContentFrame {
    ContentFrame {
        thread: ThreadId::parse("thread-1").unwrap(),
        message: MessageId::parse("message-1").unwrap(),
        mode: DeliveryMode::Queue,
        intent: FrameIntent::Text,
        from_incarnation: from.session(),
        to_incarnation: to.session(),
        lifetime_ms: 60_000,
        body: text.to_owned(),
    }
}

fn receipt(from: &Incarnation, to: &Incarnation) -> ReceiptFrame {
    ReceiptFrame {
        thread: ThreadId::parse("thread-1").unwrap(),
        message: MessageId::parse("message-1").unwrap(),
        from_incarnation: from.session(),
        to_incarnation: to.session(),
        receipt: DeliveryReceipt::Admitted,
    }
}

async fn send(from: &Peer, to: &Peer, text: &str) -> Outcome<ContentAnswer> {
    let frame = content(&from.incarnation, &to.incarnation, text);
    exchange::send_content(&from.registry, &from.incarnation, &to.selector(), &frame).await
}

async fn send_receipt(from: &Peer, to: &Peer) -> Outcome<bool> {
    let frame = receipt(&from.incarnation, &to.incarnation);
    exchange::send_receipt(&from.registry, &from.incarnation, &to.selector(), &frame).await
}

/// Everything the other side writes until it closes. A reset counts as a close.
async fn until_eof(stream: &mut UnixStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    assert!(read.is_ok(), "the peer neither answered nor closed in time");
    bytes
}

// ── A hand-driven initiator, to forge what the client never would ───────────

/// What a forged signature gets wrong. `true` fields differ from the connection.
#[derive(Clone, Copy, Default)]
struct Skew {
    op: bool,
    target: bool,
    nonce: bool,
}

const SKEWS: [(&str, Skew); 3] = [
    (
        "operation",
        Skew {
            op: true,
            target: false,
            nonce: false,
        },
    ),
    (
        "target",
        Skew {
            op: false,
            target: true,
            nonce: false,
        },
    ),
    (
        "nonce",
        Skew {
            op: false,
            target: false,
            nonce: true,
        },
    ),
];

struct Conn {
    stream: UnixStream,
    op: Operation,
    from: String,
    to: String,
    initiator_nonce: [u8; 32],
    responder_nonce: [u8; 32],
}

/// Say hello and take the listener's challenge. `None` when it closed instead.
async fn connect(socket: &Path, from: &str, to: &str, op: Operation) -> Option<Conn> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let initiator_nonce = [7u8; 32];
    let hello = ExchangeHello {
        v: EXCHANGE_VERSION,
        op: op.as_str().to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
        nonce: hex::encode(initiator_nonce),
    };
    wire::write_frame(&mut stream, &serde_json::to_vec(&hello).unwrap())
        .await
        .ok()?;
    let challenge = wire::read_frame(&mut stream).await.ok()?;
    let challenge: Challenge = serde_json::from_slice(&challenge).ok()?;
    Some(Conn {
        stream,
        op,
        from: from.to_owned(),
        to: to.to_owned(),
        initiator_nonce,
        responder_nonce: wire::decode_hex(&challenge.nonce)?,
    })
}

impl Conn {
    /// Build this connection's binding, `skew` making it wrong, and sign with it.
    fn sign(
        &self,
        signer: &Incarnation,
        skew: Skew,
        message: impl FnOnce(&Binding) -> Vec<u8>,
    ) -> [u8; 64] {
        let op = match (skew.op, self.op) {
            (false, op) => op,
            (true, Operation::Content) => Operation::Receipt,
            (true, Operation::Receipt) => Operation::Content,
        };
        let other = "0".repeat(32);
        let mut nonce = self.responder_nonce;
        if skew.nonce {
            nonce[0] ^= 1;
        }
        let binding = Binding {
            op,
            initiator: &self.from,
            responder: if skew.target { &other } else { &self.to },
            initiator_nonce: &self.initiator_nonce,
            responder_nonce: &nonce,
        };
        signer.sign(&message(&binding))
    }

    fn proof(&self, signer: &Incarnation, skew: Skew) -> Vec<u8> {
        let sig = self.sign(signer, skew, |binding| binding.initiator_proof());
        serde_json::to_vec(&Proof {
            sig: hex::encode(sig),
        })
        .unwrap()
    }

    fn sealed(&self, signer: &Incarnation, skew: Skew, payload: &[u8]) -> Vec<u8> {
        let sig = self.sign(signer, skew, |binding| binding.frame(payload));
        wire::seal(&sig, payload)
    }

    /// Write the proof and the frame, then everything the listener answers.
    async fn deliver(&mut self, proof: &[u8], sealed: &[u8]) -> Vec<u8> {
        let _ = wire::write_frame(&mut self.stream, proof).await;
        let _ = wire::write_frame_within(&mut self.stream, sealed, MAX_CONTENT_FRAME_BYTES).await;
        until_eof(&mut self.stream).await
    }
}

/// A well-formed exchange from `signer`, forged as `skew` says, to `to`.
async fn forged(
    to: &Peer,
    signer: &Incarnation,
    op: Operation,
    payload: &[u8],
    proof_skew: Skew,
    frame_skew: Skew,
) -> Vec<u8> {
    let mut conn = connect(&to.socket(), &signer.selector(), &to.selector(), op)
        .await
        .expect("the listener proves itself first");
    let proof = conn.proof(signer, proof_skew);
    let sealed = conn.sealed(signer, frame_skew, payload);
    conn.deliver(&proof, &sealed).await
}

fn payload_of(from: &Incarnation, to: &Incarnation) -> Vec<u8> {
    serde_json::to_vec(&content(from, to, "hello")).unwrap()
}

// ── Delivery ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn content_and_receipts_flow_both_ways_and_identity_comes_from_the_registration() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 0xa1).await;
    let b = Peer::start(&base, 0xb2).await;

    assert_eq!(
        send(&a, &b, "to b").await,
        Outcome::Answered(ContentAnswer {
            receipt: DeliveryReceipt::Queued
        })
    );
    assert_eq!(
        send(&b, &a, "to a").await,
        Outcome::Answered(ContentAnswer {
            receipt: DeliveryReceipt::Queued
        })
    );
    assert_eq!(send_receipt(&a, &b).await, Outcome::Answered(true));
    assert_eq!(send_receipt(&b, &a).await, Outcome::Answered(true));

    {
        let seen = b.inbox.content.lock();
        let (session, frame) = &seen[0];
        assert_eq!(
            session.scope,
            scope_of(0xa1),
            "the sender's scope, not ours"
        );
        assert_eq!(session.selector, a.selector());
        assert_eq!(frame.body, "to b");
        assert_eq!(frame.from_incarnation, a.incarnation.session());
    }
    {
        let seen = a.inbox.receipts.lock();
        assert_eq!(seen[0].0.scope, scope_of(0xb2));
        assert_eq!(seen[0].0.selector, b.selector());
    }
    assert_eq!((a.inbox.content_count(), b.inbox.receipt_count()), (1, 1));
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn two_registrations_may_claim_one_scope_and_neither_is_picked_by_it() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 0x11).await;
    let copy = Peer::start(&base, 0x11).await;
    let b = Peer::start(&base, 0x22).await;
    assert_eq!(
        registry::open_entry(&b.registry, &a.selector())
            .unwrap()
            .scope,
        scope_of(0x11)
    );
    assert_eq!(
        registry::open_entry(&b.registry, &copy.selector())
            .unwrap()
            .scope,
        scope_of(0x11)
    );

    assert!(matches!(send(&a, &b, "one").await, Outcome::Answered(_)));
    assert!(matches!(send(&copy, &b, "two").await, Outcome::Answered(_)));
    {
        let seen = b.inbox.content.lock();
        assert_eq!(seen[0].0.scope, seen[1].0.scope);
        assert_ne!(seen[0].0.selector, seen[1].0.selector);
    }
    a.exit().await;
    copy.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_content_frame_may_be_200_kib_on_the_wire_but_not_a_body_over_32_kib() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    // A control character escapes to six bytes: 32 KiB of text fills the cap.
    let heaviest = "\u{1}".repeat(32 * 1024);
    let frame = content(&a.incarnation, &b.incarnation, &heaviest);
    assert!(serde_json::to_vec(&frame).unwrap().len() > 190 * 1024);
    assert!(matches!(
        send(&a, &b, &heaviest).await,
        Outcome::Answered(_)
    ));
    assert_eq!(b.inbox.content.lock()[0].1.body, heaviest);

    let too_long = "x".repeat(32 * 1024 + 1);
    assert_eq!(
        send(&a, &b, &too_long).await,
        Outcome::NotWritten(NotWritten::Frame)
    );
    assert_eq!(b.inbox.content_count(), 1);
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn an_intent_names_its_parent_only_by_ids_and_incarnations() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let mut frame = content(&a.incarnation, &b.incarnation, "reply");
    frame.intent = FrameIntent::Reply(ParentRef {
        thread: ThreadId::parse("thread-1").unwrap(),
        message: MessageId::parse("ask-1").unwrap(),
        asker_incarnation: b.incarnation.session(),
        addressee_incarnation: a.incarnation.session(),
    });
    let outcome = exchange::send_content(&a.registry, &a.incarnation, &b.selector(), &frame).await;
    assert!(matches!(outcome, Outcome::Answered(_)));
    assert_eq!(b.inbox.content.lock()[0].1.intent, frame.intent);
    a.exit().await;
    b.exit().await;
}

#[test]
fn the_selector_is_the_hex_of_the_incarnation() {
    let session = Incarnation::new().session();
    let incarnation = Incarnation::for_session(session);
    assert_eq!(incarnation.session(), session);
    assert_eq!(incarnation.selector(), hex::encode(session.as_bytes()));
}

// ── Refusals at the listener: nothing reaches the inbox ─────────────────────

#[tokio::test]
async fn a_listener_that_does_not_know_the_initiator_serves_nobody() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let stranger = Incarnation::new();
    let frame = content(&stranger, &b.incarnation, "hi");
    let unknown = exchange::send_content(&a.registry, &stranger, &b.selector(), &frame).await;
    assert_eq!(unknown, Outcome::NotWritten(NotWritten::Refused));

    // A session that withdrew, as a replaced one has, is the same stranger.
    let mut gone = Peer::start(&base, 3).await;
    gone.publication.withdraw();
    let outcome = send(&gone, &b, "late").await;
    assert_eq!(outcome, Outcome::NotWritten(NotWritten::Refused));
    assert_eq!(b.inbox.content_count(), 0);
    a.exit().await;
    gone.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn the_right_process_with_the_wrong_key_reaches_no_inbox() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let impostor = a.incarnation.impostor_of();
    let frame = content(&a.incarnation, &b.incarnation, "forged");
    let outcome = exchange::send_content(&a.registry, &impostor, &b.selector(), &frame).await;
    // The frame was written; the listener refused the proof and said nothing.
    assert_eq!(outcome, Outcome::Unknown);
    assert_eq!(b.inbox.content_count(), 0);
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_registration_whose_pid_is_not_the_connected_process_reaches_no_inbox() {
    let (_tmp, base) = base();
    let wrong_pid = Peer::start_with(
        &base,
        Spec {
            pid: std::process::id() + 1,
            ..Spec::new(1)
        },
    )
    .await;
    let b = Peer::start(&base, 2).await;
    assert_eq!(
        send(&wrong_pid, &b, "not me").await,
        Outcome::NotWritten(NotWritten::Refused)
    );
    assert_eq!(b.inbox.content_count(), 0);
    // And the initiator checks the listener's PID the same way.
    assert_eq!(
        send(&b, &wrong_pid, "not you").await,
        Outcome::NotWritten(NotWritten::Credentials)
    );
    assert_eq!(wrong_pid.inbox.content_count(), 0);
    wrong_pid.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_foreign_uid_is_refused_on_both_sides() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let foreign = fsx::euid().wrapping_add(1);
    // A listener whose accepted UID is another one drops us before reading.
    let strict = Peer::start_with(
        &base,
        Spec {
            config: MeshConfig {
                expected_uid: foreign,
                ..MeshConfig::default()
            },
            ..Spec::new(2)
        },
    )
    .await;
    assert_eq!(
        send(&a, &strict, "hi").await,
        Outcome::NotWritten(NotWritten::Refused)
    );
    assert_eq!(strict.inbox.content_count(), 0);

    // An initiator that expects another UID of the listener writes nothing.
    let b = Peer::start(&base, 3).await;
    let frame = content(&a.incarnation, &b.incarnation, "hi");
    let config = MeshConfig {
        expected_uid: foreign,
        ..MeshConfig::default()
    };
    let outcome =
        exchange::send_content_with(config, &a.registry, &a.incarnation, &b.selector(), &frame)
            .await;
    assert_eq!(outcome, Outcome::NotWritten(NotWritten::Credentials));
    assert_eq!(b.inbox.content_count(), 0);
    a.exit().await;
    strict.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_signature_made_for_another_operation_target_or_nonce_reaches_no_inbox() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let payload = payload_of(&a.incarnation, &b.incarnation);

    // Control: the same forgery code with nothing skewed is delivered and answered.
    let none = Skew::default();
    let answered = forged(&b, &a.incarnation, Operation::Content, &payload, none, none).await;
    assert!(!answered.is_empty());
    assert_eq!(b.inbox.content_count(), 1);

    for (what, skew) in SKEWS {
        let refused = forged(&b, &a.incarnation, Operation::Content, &payload, none, skew).await;
        assert!(refused.is_empty(), "a frame signed for another {what}");
        let refused = forged(&b, &a.incarnation, Operation::Content, &payload, skew, none).await;
        assert!(refused.is_empty(), "a proof signed for another {what}");
    }
    assert_eq!(b.inbox.content_count(), 1, "only the control arrived");
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_replayed_frame_and_a_replayed_proof_reach_no_inbox() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let payload = payload_of(&a.incarnation, &b.incarnation);
    let none = Skew::default();

    let mut first = connect(
        &b.socket(),
        &a.selector(),
        &b.selector(),
        Operation::Content,
    )
    .await
    .unwrap();
    let (proof, sealed) = (
        first.proof(&a.incarnation, none),
        first.sealed(&a.incarnation, none, &payload),
    );
    assert!(!first.deliver(&proof, &sealed).await.is_empty());
    assert_eq!(b.inbox.content_count(), 1);

    // A new connection has new nonces, so the recorded frame and proof are void.
    let mut second = connect(
        &b.socket(),
        &a.selector(),
        &b.selector(),
        Operation::Content,
    )
    .await
    .unwrap();
    let fresh_proof = second.proof(&a.incarnation, none);
    assert!(second.deliver(&fresh_proof, &sealed).await.is_empty());
    let mut third = connect(
        &b.socket(),
        &a.selector(),
        &b.selector(),
        Operation::Content,
    )
    .await
    .unwrap();
    assert!(third.deliver(&proof, &sealed).await.is_empty());
    assert_eq!(b.inbox.content_count(), 1);
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_frame_must_be_from_the_initiator_to_the_listener_with_no_extra_field() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let other = Incarnation::new();
    let none = Skew::default();
    let (to, signer) = (&b, &a.incarnation);
    let signed = |payload: Vec<u8>| async move {
        forged(to, signer, Operation::Content, &payload, none, none).await
    };

    let from_other = payload_of(&other, &b.incarnation);
    assert!(signed(from_other).await.is_empty(), "claims another sender");
    let to_other = payload_of(&a.incarnation, &other);
    assert!(
        signed(to_other).await.is_empty(),
        "meant for another session"
    );

    let mut value: serde_json::Value =
        serde_json::from_slice(&payload_of(&a.incarnation, &b.incarnation)).unwrap();
    value["scope"] = serde_json::json!(scope_of(9).as_str());
    let with_scope = serde_json::to_vec(&value).unwrap();
    assert!(
        signed(with_scope).await.is_empty(),
        "a frame cannot bring a scope"
    );

    let mut receipt_value = serde_json::to_value(receipt(&a.incarnation, &b.incarnation)).unwrap();
    receipt_value["extra"] = serde_json::json!(true);
    let conn = connect(
        &b.socket(),
        &a.selector(),
        &b.selector(),
        Operation::Receipt,
    )
    .await
    .unwrap();
    let mut conn = conn;
    let bytes = serde_json::to_vec(&receipt_value).unwrap();
    let (proof, sealed) = (
        conn.proof(&a.incarnation, none),
        conn.sealed(&a.incarnation, none, &bytes),
    );
    assert!(conn.deliver(&proof, &sealed).await.is_empty());
    assert_eq!(b.inbox.content_count() + b.inbox.receipt_count(), 0);
    a.exit().await;
    b.exit().await;
}

// ── Bounds ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_declared_length_over_the_cap_is_refused_before_its_body_is_waited_for() {
    // The reader holds only the header: a reader that allocated and then waited
    // for the body would hang here, not return.
    let (mut writer, mut reader) = tokio::io::duplex(64);
    writer
        .write_all(&((MAX_CONTENT_FRAME_BYTES as u32) + 1).to_be_bytes())
        .await
        .unwrap();
    let refused = tokio::time::timeout(
        Duration::from_secs(5),
        wire::read_frame_within(&mut reader, MAX_CONTENT_FRAME_BYTES),
    )
    .await
    .expect("refused without waiting for a body");
    assert_eq!(refused.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn the_content_cap_opens_only_after_both_proofs_and_only_for_content() {
    let (_tmp, base) = base();
    let slow = MeshConfig {
        handshake_deadline: Duration::from_secs(30),
        ..MeshConfig::default()
    };
    let b = Peer::start_with(
        &base,
        Spec {
            config: slow,
            ..Spec::new(2)
        },
    )
    .await;
    let a = Peer::start(&base, 1).await;
    let none = Skew::default();

    // Before any proof only 4 KiB is read: a hello that declares more is closed.
    let mut stream = UnixStream::connect(b.socket()).await.unwrap();
    stream
        .write_all(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes())
        .await
        .unwrap();
    assert!(until_eof(&mut stream).await.is_empty());

    // After the hello the proof slot is a 4 KiB slot too.
    let mut conn = connect(
        &b.socket(),
        &a.selector(),
        &b.selector(),
        Operation::Content,
    )
    .await
    .unwrap();
    conn.stream
        .write_all(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes())
        .await
        .unwrap();
    assert!(until_eof(&mut conn.stream).await.is_empty());

    // With both proofs a content frame may declare up to the content cap, no more.
    for (op, declared) in [
        (Operation::Content, MAX_CONTENT_FRAME_BYTES + 1),
        (Operation::Receipt, MAX_FRAME_BYTES + 1),
    ] {
        let mut conn = connect(&b.socket(), &a.selector(), &b.selector(), op)
            .await
            .unwrap();
        let proof = conn.proof(&a.incarnation, none);
        wire::write_frame(&mut conn.stream, &proof).await.unwrap();
        conn.stream
            .write_all(&(declared as u32).to_be_bytes())
            .await
            .unwrap();
        assert!(
            until_eof(&mut conn.stream).await.is_empty(),
            "{} declared {declared}",
            op.as_str()
        );
    }
    assert_eq!(b.inbox.content_count() + b.inbox.receipt_count(), 0);
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn the_one_second_deadline_covers_a_stalled_exchange() {
    let (_tmp, base) = base();
    let short = MeshConfig {
        handshake_deadline: Duration::from_millis(100),
        ..MeshConfig::default()
    };
    let b = Peer::start_with(
        &base,
        Spec {
            config: short,
            ..Spec::new(2)
        },
    )
    .await;
    let a = Peer::start(&base, 1).await;
    for op in [Operation::Content, Operation::Receipt] {
        let mut conn = connect(&b.socket(), &a.selector(), &b.selector(), op)
            .await
            .unwrap();
        // Our proof never comes: the listener lets go on its own.
        assert!(until_eof(&mut conn.stream).await.is_empty());
    }
    a.exit().await;
    b.exit().await;
}

// ── The initiator proves the listener before it writes the frame ────────────

#[derive(Clone, Copy)]
enum Decoy {
    CloseAfterHello,
    GarbageProof,
    ProofForAnotherNonce,
    CutAfterFrame,
    AnswerSignedByAnotherKey,
}

/// A registered listener that is not the production one. The task returns the
/// bytes the initiator sent after its hello, where that is what the decoy reads.
async fn decoy(
    base: &Path,
    behavior: Decoy,
) -> (Arc<Incarnation>, Publication, JoinHandle<Vec<u8>>) {
    let incarnation = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(base, &incarnation).unwrap();
    publication
        .publish(&incarnation, std::process::id(), &scope_of(0xdd))
        .unwrap();
    let task = tokio::spawn(serve_decoy(listener, behavior, incarnation.clone()));
    (incarnation, publication, task)
}

async fn serve_decoy(
    listener: UnixListener,
    behavior: Decoy,
    genuine: Arc<Incarnation>,
) -> Vec<u8> {
    let Ok((mut stream, _)) = listener.accept().await else {
        return Vec::new();
    };
    let hello = wire::read_frame(&mut stream).await.unwrap();
    let hello: ExchangeHello = serde_json::from_slice(&hello).unwrap();
    let op = Operation::parse(&hello.op).unwrap();
    let initiator_nonce: [u8; 32] = wire::decode_hex(&hello.nonce).unwrap();
    if matches!(behavior, Decoy::CloseAfterHello) {
        return Vec::new();
    }
    let responder_nonce = [9u8; 32];
    let selector = genuine.selector();
    let mut other_nonce = initiator_nonce;
    other_nonce[0] ^= 1;
    let proof_nonce = match behavior {
        Decoy::ProofForAnotherNonce => other_nonce,
        _ => initiator_nonce,
    };
    let sig = match behavior {
        Decoy::GarbageProof => [0u8; 64],
        _ => genuine.sign(
            &Binding {
                op,
                initiator: &hello.from,
                responder: &selector,
                initiator_nonce: &proof_nonce,
                responder_nonce: &responder_nonce,
            }
            .responder_proof(),
        ),
    };
    let challenge = Challenge {
        nonce: hex::encode(responder_nonce),
        sig: hex::encode(sig),
    };
    wire::write_frame(&mut stream, &serde_json::to_vec(&challenge).unwrap())
        .await
        .unwrap();
    match behavior {
        Decoy::CutAfterFrame | Decoy::AnswerSignedByAnotherKey => {
            let _proof = wire::read_frame(&mut stream).await.unwrap();
            wire::read_frame_within(&mut stream, MAX_CONTENT_FRAME_BYTES)
                .await
                .unwrap();
            if matches!(behavior, Decoy::AnswerSignedByAnotherKey) {
                let answer = serde_json::to_vec(&ContentAnswer {
                    receipt: DeliveryReceipt::Queued,
                })
                .unwrap();
                let binding = Binding {
                    op,
                    initiator: &hello.from,
                    responder: &selector,
                    initiator_nonce: &initiator_nonce,
                    responder_nonce: &responder_nonce,
                };
                let signature = genuine.impostor_of().sign(&binding.answer(&answer));
                let _ = wire::write_frame(&mut stream, &wire::seal(&signature, &answer)).await;
            }
            Vec::new()
        }
        _ => {
            let mut seen = Vec::new();
            let _ = stream.read_to_end(&mut seen).await;
            seen
        }
    }
}

#[tokio::test]
async fn the_initiator_writes_no_frame_byte_to_a_listener_that_fails_its_proof() {
    for behavior in [Decoy::GarbageProof, Decoy::ProofForAnotherNonce] {
        let (_tmp, base) = base();
        let a = Peer::start(&base, 1).await;
        let (target, _publication, recorded) = decoy(&base, behavior).await;
        let frame = content(&a.incarnation, &target, "secret");
        let outcome =
            exchange::send_content(&a.registry, &a.incarnation, &target.selector(), &frame).await;
        assert_eq!(outcome, Outcome::NotWritten(NotWritten::Refused));
        let received = recorded.await.unwrap();
        assert!(
            received.is_empty(),
            "the decoy was sent {} bytes",
            received.len()
        );
        a.exit().await;
    }
}

#[tokio::test]
async fn a_connection_cut_before_the_frame_is_not_written_and_one_cut_after_is_unknown() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;

    let (target, _held, task) = decoy(&base, Decoy::CloseAfterHello).await;
    let frame = content(&a.incarnation, &target, "x");
    let before =
        exchange::send_content(&a.registry, &a.incarnation, &target.selector(), &frame).await;
    assert_eq!(before, Outcome::NotWritten(NotWritten::Refused));
    task.await.unwrap();

    let (target, _held, task) = decoy(&base, Decoy::CutAfterFrame).await;
    let frame = content(&a.incarnation, &target, "x");
    let after =
        exchange::send_content(&a.registry, &a.incarnation, &target.selector(), &frame).await;
    assert_eq!(after, Outcome::Unknown);
    task.await.unwrap();

    // The same cut for a receipt.
    let (target, _held, task) = decoy(&base, Decoy::CutAfterFrame).await;
    let frame = receipt(&a.incarnation, &target);
    let after =
        exchange::send_receipt(&a.registry, &a.incarnation, &target.selector(), &frame).await;
    assert_eq!(after, Outcome::Unknown);
    task.await.unwrap();

    // An answer signed by another key than the pinned one is not an answer.
    let (target, _held, task) = decoy(&base, Decoy::AnswerSignedByAnotherKey).await;
    let frame = content(&a.incarnation, &target, "x");
    let forged =
        exchange::send_content(&a.registry, &a.incarnation, &target.selector(), &frame).await;
    assert_eq!(forged, Outcome::Unknown);
    task.await.unwrap();
    a.exit().await;
}

#[tokio::test]
async fn an_unknown_target_is_not_written_and_nothing_is_ever_sent_twice() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let ghost = Incarnation::new();
    let frame = content(&a.incarnation, &ghost, "x");
    assert_eq!(
        exchange::send_content(&a.registry, &a.incarnation, &ghost.selector(), &frame).await,
        Outcome::NotWritten(NotWritten::Target)
    );
    assert_eq!(
        exchange::send_content(&a.registry, &a.incarnation, "not-a-selector", &frame).await,
        Outcome::NotWritten(NotWritten::Target)
    );
    // Addressing ourselves is no target.
    let own = content(&a.incarnation, &a.incarnation, "x");
    assert_eq!(
        exchange::send_content(&a.registry, &a.incarnation, &a.selector(), &own).await,
        Outcome::NotWritten(NotWritten::Target)
    );
    a.exit().await;
}

#[tokio::test]
async fn a_frame_that_does_not_name_its_two_ends_is_never_written() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let b = Peer::start(&base, 2).await;
    let stranger = Incarnation::new();
    for frame in [
        content(&stranger, &b.incarnation, "x"),
        content(&a.incarnation, &stranger, "x"),
    ] {
        let outcome =
            exchange::send_content(&a.registry, &a.incarnation, &b.selector(), &frame).await;
        assert_eq!(outcome, Outcome::NotWritten(NotWritten::Frame));
    }
    assert_eq!(b.inbox.content_count(), 0);
    a.exit().await;
    b.exit().await;
}

// ── No inbox, and what discovery shows ──────────────────────────────────────

#[tokio::test]
async fn without_an_inbox_content_and_receipt_close_unanswered_and_status_still_works() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 1).await;
    let quiet = Peer::start_with(
        &base,
        Spec {
            inbox: false,
            ..Spec::new(2)
        },
    )
    .await;
    assert_eq!(
        send(&a, &quiet, "hi").await,
        Outcome::NotWritten(NotWritten::Refused)
    );
    assert_eq!(
        send_receipt(&a, &quiet).await,
        Outcome::NotWritten(NotWritten::Refused)
    );
    for op in [Operation::Content, Operation::Receipt] {
        assert!(
            connect(&quiet.socket(), &a.selector(), &quiet.selector(), op)
                .await
                .is_none(),
            "{} got a proof from a listener with no inbox",
            op.as_str()
        );
    }

    let listing = lister::list(&base, None, &CancellationToken::new())
        .await
        .unwrap();
    let mut listed: Vec<_> = listing
        .rows
        .iter()
        .map(|row| row.selector.clone())
        .collect();
    listed.sort();
    let mut expected = vec![a.selector(), quiet.selector()];
    expected.sort();
    assert_eq!(
        listed, expected,
        "status answers whether or not there is an inbox"
    );
    a.exit().await;
    quiet.exit().await;
}

#[tokio::test]
async fn no_listing_shows_a_scope() {
    let (_tmp, base) = base();
    let a = Peer::start(&base, 0xab).await;
    let b = Peer::start(&base, 0xcd).await;
    let listing = lister::list(&base, Some(&a.selector()), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(listing.rows.len(), 2);
    for shown in [lister::render_json(&listing), lister::render_text(&listing)] {
        assert!(!shown.contains("session-"), "{shown}");
        for byte in [0xab_u8, 0xcd] {
            assert!(!shown.contains(&hex::encode([byte; 16])), "{shown}");
        }
    }
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn publishing_refuses_a_scope_that_is_not_a_session_principal() {
    let (_tmp, base) = base();
    let incarnation = Incarnation::new();
    let (publication, _listener) = Publication::create(&base, &incarnation).unwrap();
    for bad in [
        "agent-0123456789abcdef0123456789abcdef".to_owned(),
        format!("session-{}", "AB".repeat(16)),
        format!("session-{}", "ab".repeat(15)),
        format!("session-{}x", "ab".repeat(16)),
        "session-".to_owned(),
    ] {
        let scope = LocalPrincipal::parse(bad.clone()).unwrap();
        assert!(
            publication
                .publish(&incarnation, std::process::id(), &scope)
                .is_err(),
            "{bad}"
        );
    }
    let root = publication.registry_root().unwrap();
    assert!(
        registry::open_entry(&root, &incarnation.selector()).is_err(),
        "nothing was published"
    );
    publication
        .publish(&incarnation, std::process::id(), &scope_of(5))
        .unwrap();
    assert!(registry::open_entry(&root, &incarnation.selector()).is_ok());
}

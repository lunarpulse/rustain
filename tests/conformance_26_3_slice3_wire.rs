#![cfg(feature = "p2p")]
//! Story 26.3, slice 3: the paired conversation on the wire.
//!
//! Two complete hosts per test: a real pairing journal (so the alias and pair
//! generation come from the journal, never from a frame), the real
//! `IrohPeerIngress` verifier (pin, signature, validity, replay window), the real
//! `ConversationWire`, `ConversationLink` sender, `DaemonConversationHost` and
//! `ConversationReceiver`, and the durable attempt store. Most tests join the two
//! with an in-memory `PeerTransport` that hands each signed envelope to the other
//! host's ingress channel and returns exactly what its responder answered; the
//! end-to-end test uses real QUIC. No remote effect exists by default: nothing
//! outside these tests binds a front door or a sender. Every await is bounded.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use rustain::adapters::conversation::policy::ConversationPolicy;
use rustain::adapters::conversation::receiver::{
    ConversationReceiver, SenderConsent, monotonic_ms,
};
use rustain::adapters::conversation_attempt_store::FileAttemptStore;
use rustain::adapters::daemon::server::{DaemonConversationHost, WorkspaceGrantAuthority};
use rustain::adapters::iroh::IrohPeerIngress;
use rustain::adapters::peer_authority::Pairings;
use rustain::adapters::rap::{
    AgentSigner, Answer, ConversationHost, ConversationLink, ConversationWire, FRAME_TTL_MS, Frame,
    INTERRUPT_LIFETIME_MS, ITEM_LIFETIME_MS, OBSERVE_HORIZON_MS, Observed, ReceiptBody,
    SendRequest, Settle, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler,
    WIRE_VERSION, entry_hash, proof_from_verdict,
};
use rustain::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, AttemptId, AttemptRecord, ConversationItem, DeliveryIntent,
    DeliveryMode, DeliveryReceipt, GrantId, ItemKey, ItemParts, LastConfirmed, LocalAuthor,
    LocalPrincipal, MessageId, NotSentReason, Origin, Principal, PrincipalKey, RefusalReason,
    SendHandle, SessionIncarnation, ThreadId,
};
use rustain::domain::models::{
    AgentEnvelope, AgentId, AgentMessage, CorrelationId, FrameOutcome, FrameRefusal, FrameReply,
    FrameVerdict, MessageKind, PathObservation, PeerId,
};
use rustain::domain::ports::conversation_delivery::{
    AttemptStore, AttemptStoreError, AttemptUpdate, ConversationDelivery, SubmitError,
};
use rustain::domain::ports::{
    AgentMessageBus, FrameResponder, InboundFrame, PeerAddress, PeerDeliveryRecord,
    PeerInteractionRecorder, PeerTransport, PeerTransportError, RelationshipDeliveryPolicy,
    TransportRefusalRecord,
};
use rustain::domain::services::conversation_mailbox::Startup;
use rustain::domain::services::pairing::Hex;
use rustain::domain::services::pairing::Proof;
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

const BOUND: Duration = Duration::from_secs(30);

fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

/// A promoted pairing with `alias` for the peer holding `key`, made the way a ceremony makes it:
/// recorded, proving, then promoted on matching evidence.
fn pair(dir: &std::path::Path, ceremony: Hex<16>, alias: &str, key: [u8; 32]) {
    let journal = Pairings::for_workspace(dir);
    journal
        .begin_pending(ceremony, alias, Hex(key))
        .expect("begin pairing");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("the roster accepts the peer");
    journal
        .promote(&Proof {
            ceremony,
            peer: grant.remote.clone(),
            relay: String::new(),
            generation: grant.generation,
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
        })
        .expect("promote");
}

fn peer_of(seed: u8) -> PeerId {
    PeerId::from_public_key(&signing_key(seed).verifying_key().to_bytes()).expect("peer id")
}

// ---- a consent card the test controls -----------------------------------------------

struct Consent {
    answer: Mutex<VerifiedPeerConsent>,
    calls: AtomicUsize,
    /// When set, a card stays open until `open_card` is notified.
    gate: Option<Arc<Notify>>,
    /// Set once the writer has answered the open card; later cards pass at once.
    open: AtomicBool,
}

impl Consent {
    fn new(answer: VerifiedPeerConsent) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(answer),
            calls: AtomicUsize::new(0),
            gate: None,
            open: AtomicBool::new(false),
        })
    }

    fn gated(answer: VerifiedPeerConsent) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(answer),
            calls: AtomicUsize::new(0),
            gate: Some(Arc::new(Notify::new())),
            open: AtomicBool::new(false),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The writer answers the open card.
    fn answer_card(&self) {
        self.open.store(true, Ordering::SeqCst);
        self.gate.as_ref().expect("a gated card").notify_waiters();
    }
}

#[async_trait]
impl SenderConsent for Consent {
    async fn conversation_consent(
        &self,
        _peer: &PeerId,
        _preview: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            loop {
                let opened = gate.notified();
                tokio::pin!(opened);
                opened.as_mut().enable();
                if self.open.load(Ordering::SeqCst) {
                    break;
                }
                opened.await;
            }
        }
        Ok(*self.answer.lock().await)
    }
}

// ---- the in-memory wire --------------------------------------------------------------

/// Hands each envelope to the other host's ingress and returns what its
/// responder said, mapped exactly as the real transport maps a decoded reply.
struct Loop {
    from: PeerId,
    to: mpsc::Sender<InboundFrame>,
    /// The `op` of every frame written, in order.
    sent: parking_lot::Mutex<Vec<String>>,
    envelopes: parking_lot::Mutex<Vec<AgentEnvelope<serde_json::Value>>>,
    /// Deliver, let the receiver decide, but report no readable answer.
    lose_reply: AtomicBool,
    /// Hold the next content frame in the transport (so the sender's lane stays
    /// occupied) until `released` is notified; `reached` says it is being held.
    hold_next_content: AtomicBool,
    reached: Notify,
    released: Notify,
}

impl Loop {
    fn new(from: PeerId, to: mpsc::Sender<InboundFrame>) -> Arc<Self> {
        Arc::new(Self {
            from,
            to,
            sent: parking_lot::Mutex::new(Vec::new()),
            envelopes: parking_lot::Mutex::new(Vec::new()),
            lose_reply: AtomicBool::new(false),
            hold_next_content: AtomicBool::new(false),
            reached: Notify::new(),
            released: Notify::new(),
        })
    }

    fn ops(&self) -> Vec<String> {
        self.sent.lock().clone()
    }

    fn count(&self, op: &str) -> usize {
        self.sent.lock().iter().filter(|seen| *seen == op).count()
    }
}

#[async_trait]
impl PeerTransport for Loop {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        PeerAddress::from_bytes(vec![1])
    }

    async fn dial(&self, _peer: &PeerId) -> Result<(), PeerTransportError> {
        Ok(())
    }

    async fn send_to(
        &self,
        _peer: &PeerId,
        envelope: AgentEnvelope<serde_json::Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let op = envelope.body["op"].as_str().unwrap_or("?").to_owned();
        if op == "content" && self.hold_next_content.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.released.notified().await;
        }
        self.sent.lock().push(op);
        self.envelopes.lock().push(envelope.clone());
        let (responder, answer) = FrameResponder::channel();
        self.to
            .send(InboundFrame {
                envelope,
                peer_id: self.from.clone(),
                responder: Some(responder),
            })
            .await
            .map_err(|_| PeerTransportError::Closed)?;
        let reply = match tokio::time::timeout(Duration::from_secs(20), answer).await {
            Ok(Ok(reply)) if !self.lose_reply.load(Ordering::SeqCst) => reply,
            _ => return Ok(FrameVerdict::unanswered()),
        };
        Ok(verdict_of(reply))
    }

    fn inbound(&self) -> Result<mpsc::Receiver<InboundFrame>, PeerTransportError> {
        Err(PeerTransportError::InboundUnavailable)
    }

    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        Ok(())
    }
}

fn verdict_of(reply: FrameReply) -> FrameVerdict {
    let verdict = match reply.outcome {
        FrameOutcome::Accepted => FrameVerdict::accepted(PathObservation::Direct),
        FrameOutcome::Refused(class) => FrameVerdict::refused(class, PathObservation::Direct),
        FrameOutcome::Unanswered => FrameVerdict::unanswered(),
    };
    let verdict = match reply.expected {
        Some(expected) => verdict.with_expected(expected),
        None => verdict,
    };
    match reply.answer {
        Some(answer) => verdict.with_answer(answer),
        None => verdict,
    }
}

// ---- a store that fails ---------------------------------------------------------------

struct BrokenStore(AttemptStoreError);

impl AttemptStore for BrokenStore {
    fn begin(&self, _: &AttemptRecord, _: u64) -> Result<(), AttemptStoreError> {
        Err(self.0.clone())
    }
    fn update(&self, _: &AttemptId, _: AttemptUpdate) -> Result<AttemptRecord, AttemptStoreError> {
        Err(self.0.clone())
    }
    fn get(&self, _: &AttemptId) -> Option<AttemptRecord> {
        None
    }
    fn records(&self) -> Vec<AttemptRecord> {
        Vec::new()
    }
}

// ---- one complete host -----------------------------------------------------------------

struct Node {
    _dir: tempfile::TempDir,
    _store_dir: tempfile::TempDir,
    dir: std::path::PathBuf,
    peer: PeerId,
    local: LocalPrincipal,
    receiver: Arc<ConversationReceiver>,
    consent: Arc<Consent>,
    host: Arc<DaemonConversationHost>,
    link: Arc<ConversationLink>,
    wire: Arc<ConversationWire>,
    out: Arc<Loop>,
    shutdown: CancellationToken,
}

struct Spec {
    seed: u8,
    name: &'static str,
    other_seed: u8,
    /// What this host's operator says about the other peer (`accept`), or `None`
    /// to leave conversation off.
    policy: Option<&'static str>,
    can_interrupt: bool,
    consent: Arc<Consent>,
    /// Pair with the other peer through the journal (a confirmed pairing).
    paired: bool,
    bind_wire: bool,
    deadline: Duration,
    store: Option<Arc<dyn AttemptStore>>,
    /// The receiver's clock, when a test moves it by hand instead of letting it run.
    clock: Option<Arc<AtomicU64>>,
}

impl Spec {
    fn new(seed: u8, name: &'static str, other_seed: u8) -> Self {
        Self {
            seed,
            name,
            other_seed,
            policy: Some("allow"),
            can_interrupt: false,
            consent: Consent::new(VerifiedPeerConsent::Accept),
            paired: true,
            bind_wire: true,
            deadline: Duration::from_secs(10),
            store: None,
            clock: None,
        }
    }
}

fn front_door() -> Arc<VerifiedPeerFrameHandler> {
    struct Refuses;
    #[async_trait]
    impl VerifiedPeerConsumer for Refuses {
        async fn consent(
            &self,
            _: &AgentId,
            _: &AgentMessage,
            _: &PeerId,
        ) -> Result<VerifiedPeerConsent, String> {
            Ok(VerifiedPeerConsent::Decline)
        }
        async fn ingest(&self, _: &AgentId, _: AgentMessage, _: &PeerId) -> Result<(), String> {
            Err("the message front door must not be reached".to_owned())
        }
    }
    #[derive(Default)]
    struct Recorder;
    #[async_trait]
    impl PeerInteractionRecorder for Recorder {
        async fn record_peer_delivery(&self, _: PeerDeliveryRecord) -> Result<(), String> {
            Ok(())
        }
        async fn record_transport_refusal(&self, _: TransportRefusalRecord) -> Result<(), String> {
            Ok(())
        }
    }
    let (domain_tx, _rx) = mpsc::unbounded_channel();
    std::mem::forget(_rx);
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        Arc::new(ArcSwap::from_pointee(bus)),
        domain_tx,
        Arc::new(Refuses),
        Arc::new(Recorder),
    ))
}

fn wall_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("fits")
}

fn policy_text(other: &PeerId, accept: &str, can_interrupt: bool) -> String {
    format!(
        "[tools.config.conversation]\nenabled = true\n[tools.config.conversation.peers.{}]\n\
         accept = \"{accept}\"\ncan_interrupt = {can_interrupt}\n",
        other.as_str()
    )
}

/// Two hosts, joined. `a` talks to `b` and `b` to `a`.
async fn rig(a: Spec, b: Spec) -> (Node, Node) {
    let (tx_a, rx_a) = mpsc::channel(16);
    let (tx_b, rx_b) = mpsc::channel(16);
    let a_peer = peer_of(a.seed);
    let b_peer = peer_of(b.seed);
    let a_out = Loop::new(a_peer.clone(), tx_b);
    let b_out = Loop::new(b_peer.clone(), tx_a);
    let node_a = node(a, rx_a, a_out.clone(), a_out).await;
    let node_b = node(b, rx_b, b_out.clone(), b_out).await;
    (node_a, node_b)
}

/// `out` only counts frames for the in-memory tests; `transport` is what the link
/// really writes to (the same object there, real QUIC in the end-to-end test).
async fn node(
    spec: Spec,
    inbound: mpsc::Receiver<InboundFrame>,
    out: Arc<Loop>,
    transport: Arc<dyn PeerTransport>,
) -> Node {
    let dir = tempfile::tempdir().expect("dir");
    let store_dir = tempfile::tempdir().expect("store dir");
    let peer = peer_of(spec.seed);
    let other = peer_of(spec.other_seed);
    let other_key = signing_key(spec.other_seed).verifying_key().to_bytes();
    if spec.paired {
        pair(dir.path(), Hex([spec.other_seed; 16]), spec.name, other_key);
    } else {
        // A manual pin: admitted by the transport roster, never a conversation.
        let x =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, other_key);
        std::fs::create_dir_all(dir.path().join(".rustain")).expect("config dir");
        std::fs::write(
            dir.path().join(".rustain/p2p.json"),
            format!(
                r#"{{"listen":true,"agents":{{"{}":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}}}}}"#,
                spec.name
            ),
        )
        .expect("manual pin");
    }
    let policy = match spec.policy {
        Some(accept) => {
            let value: toml::Value =
                toml::from_str(&policy_text(&other, accept, spec.can_interrupt)).expect("toml");
            ConversationPolicy::from_tools_config(value.get("tools").and_then(|t| t.get("config")))
                .expect("policy")
        }
        None => ConversationPolicy::disabled(),
    };
    let local = LocalPrincipal::parse(format!("host-{}", spec.seed)).expect("local");
    let mut incarnation = [0_u8; 16];
    incarnation[0] = spec.seed;
    incarnation[1] = 1;
    let receiver = Arc::new(ConversationReceiver::new(
        local.clone(),
        SessionIncarnation::from_bytes(incarnation),
        policy,
        Startup::ProvenFresh,
        match &spec.clock {
            Some(clock) => {
                let reader = Arc::clone(clock);
                Arc::new(move || reader.load(Ordering::SeqCst))
                    as Arc<dyn Fn() -> u64 + Send + Sync>
            }
            None => monotonic_ms(),
        },
        Arc::new(WorkspaceGrantAuthority::new(dir.path().to_path_buf())),
    ));
    let host = Arc::new(DaemonConversationHost::new(
        Arc::clone(&receiver),
        spec.consent.clone(),
    ));
    let store: Arc<dyn AttemptStore> = match spec.store {
        Some(store) => store,
        None => Arc::new(FileAttemptStore::open(store_dir.path()).expect("attempt store")),
    };
    let signer = AgentSigner::from_signing_key(signing_key(spec.seed));
    let link = ConversationLink::new(
        transport,
        signer,
        host.clone() as Arc<dyn ConversationHost>,
        store,
        wall_ms,
    );
    let wire = Arc::new(
        ConversationWire::new(host.clone() as Arc<dyn ConversationHost>, Arc::clone(&link))
            .with_deadline(spec.deadline),
    );
    let ingress = Arc::new(IrohPeerIngress::with_inbound(
        inbound,
        front_door(),
        dir.path().to_path_buf(),
        wall_ms,
    ));
    if spec.bind_wire {
        assert!(ingress.bind_conversation(Arc::clone(&wire)));
        assert!(
            !ingress.bind_conversation(Arc::clone(&wire)),
            "a front door binds once"
        );
    }
    let shutdown = CancellationToken::new();
    let run = Arc::clone(&ingress);
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = run.run(token).await;
    });
    Node {
        dir: dir.path().to_path_buf(),
        _dir: dir,
        _store_dir: store_dir,
        peer,
        local,
        receiver,
        consent: spec.consent,
        host,
        link,
        wire,
        out,
        shutdown,
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn request(to: &Node, intent: DeliveryIntent, mode: DeliveryMode, body: &str) -> SendRequest {
    SendRequest {
        peer: to.peer.clone(),
        author: LocalAuthor::Writer,
        thread: None,
        intent,
        mode,
        body: body.to_owned(),
    }
}

/// Send one message from `from` to `to` and wait for the attempt to settle.
async fn send_and_settle(
    from: &Node,
    to: &Node,
    intent: DeliveryIntent,
    mode: DeliveryMode,
    body: &str,
) -> (rustain::adapters::rap::Submitted, Vec<Observed>) {
    let submitted = tokio::time::timeout(
        BOUND,
        from.link.submit_request(request(to, intent, mode, body)),
    )
    .await
    .expect("submit is bounded")
    .expect("submitted");
    let observation = tokio::time::timeout(
        BOUND,
        from.link
            .observe(&submitted.attempt, 0, Duration::from_secs(20)),
    )
    .await
    .expect("observe is bounded")
    .expect("attempt is tracked");
    assert!(
        !observation.events.is_empty(),
        "the attempt produced a receipt: {observation:?}"
    );
    (submitted, observation.events)
}

fn item_key(from: &Node, message: &MessageId) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Peer(from.peer.clone()),
        message: message.clone(),
    }
}

fn last(events: &[Observed]) -> DeliveryReceipt {
    events
        .iter()
        .rfind(|event| !event.late)
        .expect("an event")
        .receipt
        .clone()
}

// ---- verdict proof (R1) ----------------------------------------------------------------

#[test]
fn a_verdict_proves_only_what_the_receiver_authored() {
    let typed = |receipt| {
        serde_json::to_string(&Answer::Verdict {
            v: WIRE_VERSION,
            receipt,
        })
        .expect("answer")
    };
    let unknown = DeliveryReceipt::Unknown(LastConfirmed::Nothing);
    let n = LastConfirmed::Nothing;
    // The receiver's own queued / held receipt is believed.
    assert_eq!(
        proof_from_verdict(
            FrameOutcome::Accepted,
            Some(&typed(DeliveryReceipt::Queued)),
            n
        ),
        DeliveryReceipt::Queued
    );
    // A definitive decline needs the typed proof; the class alone is a negative frame.
    assert_eq!(
        proof_from_verdict(
            FrameOutcome::Refused(FrameRefusal::Declined),
            Some(&typed(DeliveryReceipt::Refused(
                RefusalReason::ConsentDeclined
            ))),
            n
        ),
        DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)
    );
    assert_eq!(
        proof_from_verdict(FrameOutcome::Refused(FrameRefusal::Declined), None, n),
        unknown,
        "a bare `declined` is not proof of no effect"
    );
    // Ambiguous and replay refusals, and no answer, are unknown (and never resent).
    for outcome in [
        FrameOutcome::Refused(FrameRefusal::Unavailable),
        FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch),
        FrameOutcome::Refused(FrameRefusal::SignatureInvalid),
        FrameOutcome::Refused(FrameRefusal::Malformed),
        FrameOutcome::Refused(FrameRefusal::Unclassified),
        FrameOutcome::Unanswered,
    ] {
        assert_eq!(proof_from_verdict(outcome, None, n), unknown, "{outcome:?}");
    }
    // Fresh admission denied before ingest is definitive (and says nothing about why:
    // it is not a revocation); so is an expired frame.
    assert_eq!(
        proof_from_verdict(FrameOutcome::Refused(FrameRefusal::NotAdmitted), None, n),
        DeliveryReceipt::Refused(RefusalReason::NotAdmitted)
    );
    // An accepted frame that carries no mailbox receipt, or a receipt the
    // receiver may not author at this stage, claims nothing.
    assert_eq!(proof_from_verdict(FrameOutcome::Accepted, None, n), unknown);
    assert_eq!(
        proof_from_verdict(
            FrameOutcome::Accepted,
            Some(&typed(DeliveryReceipt::Admitted)),
            n
        ),
        unknown,
        "`admitted` is the provider's evidence, never the transport's"
    );
    // The last confirmed milestone is carried, not invented.
    assert_eq!(
        proof_from_verdict(FrameOutcome::Unanswered, None, LastConfirmed::Held),
        DeliveryReceipt::Unknown(LastConfirmed::Held)
    );
}

// ---- negotiation and content over the real verifier -----------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ask_is_signed_negotiated_and_queued_with_the_origin_from_the_journal() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "what is the fact?",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        // Hello, then exactly one content frame: no resend, no extra write.
        assert_eq!(hq.out.ops(), ["hello", "content"]);
        // The receiver's item carries the alias its own journal gives the peer.
        let key = item_key(&hq, &sent.message);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Queued)
        );
        assert_eq!(srv.consent.calls(), 1, "the consent card was asked once");
        assert_eq!(
            srv.host.reply_wanted().len(),
            1,
            "the ask is open at the receiver"
        );
        // The durable, body-free attempt record survived and says queued.
        let record = hq
            .link
            .observe(&sent.attempt, 0, Duration::from_secs(1))
            .await;
        assert!(record.is_some());
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_content_is_held_and_consent_decline_is_a_definitive_refusal() {
    tokio::time::timeout(BOUND, async {
        let mut hold = Spec::new(2, "hq", 1);
        hold.policy = Some("hold");
        let (hq, srv) = rig(Spec::new(1, "srv", 2), hold).await;
        let (_, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "unsolicited",
        )
        .await;
        assert!(
            matches!(last(&events), DeliveryReceipt::Held(_)),
            "held, not queued: {events:?}"
        );

        let mut decline = Spec::new(2, "hq", 1);
        decline.consent = Consent::new(VerifiedPeerConsent::Decline);
        let (hq, srv) = rig(Spec::new(1, "srv", 2), decline).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "declined",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)
        );
        assert_eq!(hq.out.count("content"), 1, "a decline is never resent");
        let key = item_key(&hq, &sent.message);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Refused(RefusalReason::ConsentDeclined))
        );
    })
    .await
    .expect("bounded");
}

/// R1: consent that settles AFTER the sender received a negative frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_settling_after_a_negative_frame_is_unknown_then_late_evidence_never_a_resend() {
    tokio::time::timeout(BOUND, async {
        let mut slow = Spec::new(2, "hq", 1);
        slow.consent = Consent::gated(VerifiedPeerConsent::Accept);
        slow.deadline = Duration::from_millis(300);
        let consent = slow.consent.clone();
        let (hq, srv) = rig(Spec::new(1, "srv", 2), slow).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "late consent",
        )
        .await;
        // The sender heard `Unavailable`: unknown, with nothing confirmed.
        assert_eq!(
            last(&events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        let key = item_key(&hq, &sent.message);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            None,
            "nothing was admitted while the card was open"
        );
        // The writer now allows. The message is ingested exactly once...
        consent.answer_card();
        let late = tokio::time::timeout(
            BOUND,
            hq.link
                .observe(&sent.attempt, events.len(), Duration::from_secs(20)),
        )
        .await
        .expect("bounded")
        .expect("tracked");
        // ...and the sender is told as separately attributed late evidence; its
        // `unknown` is not rewritten and nothing was resent.
        assert_eq!(late.events.len(), 1, "{late:?}");
        assert!(late.events[0].late);
        assert_eq!(late.events[0].receipt, DeliveryReceipt::Queued);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Queued)
        );
        assert_eq!(hq.out.count("content"), 1, "no resend");
        assert_eq!(consent.calls(), 1);
        // The parked replay reservation resolved: the next message goes through.
        let (_, next) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "after the late one",
        )
        .await;
        assert_eq!(last(&next), DeliveryReceipt::Queued);
    })
    .await
    .expect("bounded");
}

/// RR-263-21: where a feed waits on an open consent card the sender is told so with a
/// typed `pending`, beside (never instead of) AC7's negative `unavailable`: the receipt
/// stays `unknown(last_confirmed)`. Only a frame really parked on a card is pending;
/// the late decision clears it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_parked_on_a_consent_card_is_typed_pending_and_the_late_decision_clears_it() {
    use rustain::adapters::rap::decision_pending_from_verdict;
    tokio::time::timeout(BOUND, async {
        // The typed fact is only ever the negative `unavailable` carrying the marker.
        let pending = Answer::Pending { v: WIRE_VERSION };
        let text = serde_json::to_string(&pending).expect("encodes");
        assert!(decision_pending_from_verdict(
            FrameOutcome::Refused(FrameRefusal::Unavailable),
            Some(&text)
        ));
        for outcome in [
            FrameOutcome::Accepted,
            FrameOutcome::Refused(FrameRefusal::Declined),
            FrameOutcome::Refused(FrameRefusal::NotAdmitted),
            FrameOutcome::Unanswered,
        ] {
            assert!(
                !decision_pending_from_verdict(outcome, Some(&text)),
                "{outcome:?}"
            );
        }
        assert!(!decision_pending_from_verdict(
            FrameOutcome::Refused(FrameRefusal::Unavailable),
            None
        ));
        assert_eq!(
            proof_from_verdict(
                FrameOutcome::Refused(FrameRefusal::Unavailable),
                Some(&text),
                LastConfirmed::Nothing
            ),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            "pending never changes the receipt (AC7)"
        );

        let mut slow = Spec::new(2, "hq", 1);
        slow.consent = Consent::gated(VerifiedPeerConsent::Accept);
        slow.deadline = Duration::from_millis(300);
        let consent = slow.consent.clone();
        let (hq, srv) = rig(Spec::new(1, "srv", 2), slow).await;
        let submitted = hq
            .link
            .submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                "parked",
            ))
            .await
            .expect("submitted");
        let first = hq
            .link
            .observe(&submitted.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            last(&first.events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        assert!(first.decision_pending, "the card is open: {first:?}");

        // Past the per-peer bound the same negative verdict carries no pending marker:
        // nothing is parked for that frame.
        for n in 0..4 {
            let _ = send_and_settle(
                &hq,
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                &format!("fill {n}"),
            )
            .await;
        }
        let over = hq
            .link
            .submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                "over",
            ))
            .await
            .expect("submitted");
        let over = hq
            .link
            .observe(&over.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            last(&over.events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        assert!(!over.decision_pending, "refused before any card: {over:?}");

        consent.answer_card();
        let late = hq
            .link
            .observe(&submitted.attempt, first.next, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert!(late.events[0].late);
        assert!(!late.decision_pending, "the decision arrived: {late:?}");
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_decline_after_a_negative_frame_is_late_refusal_and_the_item_never_lands() {
    tokio::time::timeout(BOUND, async {
        let mut slow = Spec::new(2, "hq", 1);
        slow.consent = Consent::gated(VerifiedPeerConsent::Decline);
        slow.deadline = Duration::from_millis(300);
        let consent = slow.consent.clone();
        let (hq, srv) = rig(Spec::new(1, "srv", 2), slow).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "will be declined late",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        consent.answer_card();
        let late = hq
            .link
            .observe(&sent.attempt, events.len(), Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            late.events[0],
            Observed {
                receipt: DeliveryReceipt::Refused(RefusalReason::ConsentDeclined),
                late: true
            }
        );
        let key = item_key(&hq, &sent.message);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Refused(RefusalReason::ConsentDeclined))
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_verdict_after_the_write_is_unknown_and_the_message_still_lands_once() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let handle = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        hq.out.lose_reply.store(true, Ordering::SeqCst);
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t-loss").unwrap(),
            message: MessageId::parse("m-loss").unwrap(),
            mode: DeliveryMode::Steer,
            origin: Origin::local(LocalAuthor::Writer, hq.local.clone()),
            source_incarnation: hq.host.incarnation(),
            destination: handle.clone(),
            body: "lost verdict".to_owned(),
        })
        .unwrap();
        let attempt = hq
            .link
            .submit(&SendHandle::authorize(handle), item)
            .await
            .expect("submitted");
        let observation = hq
            .link
            .observe(&attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            observation.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Unknown(LastConfirmed::Nothing))
        );
        assert!(observation.terminal);
        let key = item_key(&hq, &MessageId::parse("m-loss").unwrap());
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Queued),
            "the receiver took it although the sender never heard"
        );
        assert_eq!(hq.out.count("content"), 1, "never resent");
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_signed_for_an_earlier_incarnation_is_refused_before_consent_or_any_hold() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let mut stale = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        stale.incarnation = SessionIncarnation::from_bytes([9; 16]);
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t-old").unwrap(),
            message: MessageId::parse("m-old").unwrap(),
            mode: DeliveryMode::Steer,
            origin: Origin::local(LocalAuthor::Writer, hq.local.clone()),
            source_incarnation: hq.host.incarnation(),
            destination: stale.clone(),
            body: "from an earlier life of the receiver".to_owned(),
        })
        .unwrap();
        let attempt = hq
            .link
            .submit(&SendHandle::authorize(stale), item)
            .await
            .expect("submitted");
        let observation = hq
            .link
            .observe(&attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            observation.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Refused(RefusalReason::StaleIncarnation))
        );
        assert_eq!(srv.consent.calls(), 0, "no consent card for stale content");
        let key = item_key(&hq, &MessageId::parse("m-old").unwrap());
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            None,
            "nothing was held, queued or remembered as work"
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_pairing_is_a_definitive_refusal_on_the_very_next_content_frame() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let destination = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        Pairings::for_workspace(&srv.dir)
            .revoke("hq")
            .expect("srv revokes hq");
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t-rev").unwrap(),
            message: MessageId::parse("m-rev").unwrap(),
            mode: DeliveryMode::Steer,
            origin: Origin::local(LocalAuthor::Writer, hq.local.clone()),
            source_incarnation: hq.host.incarnation(),
            destination: destination.clone(),
            body: "after the revoke".to_owned(),
        })
        .unwrap();
        let attempt = hq
            .link
            .submit(&SendHandle::authorize(destination), item)
            .await
            .expect("submitted");
        let observation = hq
            .link
            .observe(&attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            observation.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Refused(RefusalReason::NotAdmitted))
        );
        assert_eq!(srv.consent.calls(), 0);
    })
    .await
    .expect("bounded");
}

// ---- fail closed: cold, legacy, store, authorization ---------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_default_legacy_and_unpaired_peers_fail_closed_with_no_content_written() {
    tokio::time::timeout(BOUND, async {
        let not_sent = |result: Result<rustain::adapters::rap::Submitted, SubmitError>| {
            assert_eq!(
                result.err(),
                Some(SubmitError::NotSent(NotSentReason::Preflight))
            );
        };
        // A receiver that never bound a front door (the cold default).
        let mut cold = Spec::new(2, "hq", 1);
        cold.bind_wire = false;
        let (hq, srv) = rig(Spec::new(1, "srv", 2), cold).await;
        not_sent(
            hq.link
                .submit_request(request(
                    &srv,
                    DeliveryIntent::Text,
                    DeliveryMode::Steer,
                    "x",
                ))
                .await,
        );
        assert_eq!(
            hq.out.ops(),
            ["hello"],
            "only the content-free hello was written"
        );
        assert_eq!(srv.consent.calls(), 0);

        // A receiver whose operator left conversation off.
        let mut off = Spec::new(2, "hq", 1);
        off.policy = None;
        let (hq, srv) = rig(Spec::new(1, "srv", 2), off).await;
        not_sent(
            hq.link
                .submit_request(request(
                    &srv,
                    DeliveryIntent::Text,
                    DeliveryMode::Steer,
                    "x",
                ))
                .await,
        );
        assert_eq!(hq.out.ops(), ["hello"]);

        // A peer that is pinned by hand but was never paired (a legacy peer): this
        // side refuses before writing anything at all.
        let mut legacy = Spec::new(1, "srv", 2);
        legacy.paired = false;
        let (hq, srv) = rig(legacy, Spec::new(2, "hq", 1)).await;
        not_sent(
            hq.link
                .submit_request(request(
                    &srv,
                    DeliveryIntent::Text,
                    DeliveryMode::Steer,
                    "x",
                ))
                .await,
        );
        assert!(hq.out.ops().is_empty(), "{:?}", hq.out.ops());

        // The sender's own operator has conversation off: not authorized, nothing written.
        let mut quiet = Spec::new(1, "srv", 2);
        quiet.policy = None;
        let (hq, srv) = rig(quiet, Spec::new(2, "hq", 1)).await;
        assert_eq!(
            hq.link
                .submit_request(request(
                    &srv,
                    DeliveryIntent::Text,
                    DeliveryMode::Steer,
                    "x"
                ))
                .await
                .err(),
            Some(SubmitError::NotSent(NotSentReason::NotAuthorized))
        );
        assert!(hq.out.ops().is_empty());
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_that_cannot_record_the_attempt_refuses_before_any_content_is_written() {
    tokio::time::timeout(BOUND, async {
        for (error, reason) in [
            (
                AttemptStoreError::Unwritable,
                NotSentReason::StoreUnavailable,
            ),
            (AttemptStoreError::Full, NotSentReason::StoreFull),
        ] {
            let mut sender = Spec::new(1, "srv", 2);
            sender.store = Some(Arc::new(BrokenStore(error)));
            let (hq, srv) = rig(sender, Spec::new(2, "hq", 1)).await;
            let result = hq
                .link
                .submit_request(request(
                    &srv,
                    DeliveryIntent::Text,
                    DeliveryMode::Steer,
                    "x",
                ))
                .await;
            assert_eq!(result.err(), Some(SubmitError::NotSent(reason)));
            assert_eq!(hq.out.count("content"), 0, "zero content writes");
            assert_eq!(srv.consent.calls(), 0);
        }
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_without_the_receivers_separate_permission_is_refused_not_downgraded() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Interrupt,
            "stop what you are doing",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::InterruptNotPermitted)
        );
        let key = item_key(&hq, &sent.message);
        assert_ne!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Queued),
            "not queued as a steer"
        );
    })
    .await
    .expect("bounded");
}

// ---- replies --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_names_its_ask_and_settles_only_that_ask_a_foreign_parent_is_refused() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (first, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "first question",
        )
        .await;
        let (second, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "second question",
        )
        .await;
        let mut wanted = srv.host.reply_wanted();
        wanted.sort_by(|a, b| a.0.message.cmp(&b.0.message));
        assert_eq!(wanted.len(), 2);
        let handle_for = |message: &MessageId| -> AskHandle {
            wanted
                .iter()
                .find(|(handle, _)| &handle.message == message)
                .map(|(handle, _)| handle.clone())
                .expect("open ask")
        };
        // Answer the SECOND ask first, then a forged parent.
        let (reply, events) = send_and_settle(
            &srv,
            &hq,
            DeliveryIntent::Reply(handle_for(&second.message)),
            DeliveryMode::Steer,
            "answer to the second",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        let hq_second = hq
            .link
            .observe(&second.attempt, 0, Duration::from_secs(1))
            .await
            .expect("tracked");
        assert!(
            hq_second
                .events
                .iter()
                .any(|e| e.receipt == DeliveryReceipt::Answered(reply.message.clone())),
            "only the selected parent settles: {hq_second:?}"
        );
        let hq_first = hq
            .link
            .observe(&first.attempt, 0, Duration::from_secs(1))
            .await
            .expect("tracked");
        assert!(
            !hq_first
                .events
                .iter()
                .any(|e| matches!(e.receipt, DeliveryReceipt::Answered(_))),
            "the other ask stays open: {hq_first:?}"
        );
        let mut foreign = handle_for(&first.message);
        foreign.message = MessageId::parse("m-never-asked").unwrap();
        let (_, events) = send_and_settle(
            &srv,
            &hq,
            DeliveryIntent::Reply(foreign),
            DeliveryMode::Steer,
            "answer to nothing",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::UnknownParent)
        );
        // A second reply to the already-answered ask is refused too.
        let (_, events) = send_and_settle(
            &srv,
            &hq,
            DeliveryIntent::Reply(handle_for(&second.message)),
            DeliveryMode::Steer,
            "answer again",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::ParentConsumed)
        );
    })
    .await
    .expect("bounded");
}

// ---- the codec refuses what it does not know ---------------------------------------------

fn signed(
    sender_seed: u8,
    sequence: u64,
    prev_hash: Vec<u8>,
    body: serde_json::Value,
) -> AgentEnvelope<serde_json::Value> {
    signed_until(sender_seed, sequence, prev_hash, body, wall_ms() + 60_000)
}

fn signed_until(
    sender_seed: u8,
    sequence: u64,
    prev_hash: Vec<u8>,
    body: serde_json::Value,
    not_after: i64,
) -> AgentEnvelope<serde_json::Value> {
    let signer = AgentSigner::from_signing_key(signing_key(sender_seed));
    let id = signer.identity().peer_id.as_str().to_owned();
    signer
        .sign(
            AgentId::from_peer_path(&format!("{id}/conversation")).unwrap(),
            AgentId::from_peer_path(&format!("{id}/conversation-peer")).unwrap(),
            CorrelationId::new(format!("hand-{sequence}")),
            MessageKind::Conversation,
            String::new(),
            sequence,
            not_after,
            format!("hand-{sequence}"),
            prev_hash,
            body,
        )
        .expect("sign")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_kinds_versions_fields_and_misaddressed_frames_are_refused_with_no_effect() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let to = srv.peer.as_str();
        let inc = serde_json::to_value(srv.host.incarnation()).unwrap();
        let grant =
            serde_json::to_value(srv.host.paired(&hq.peer).await.expect("paired").grant).unwrap();
        // A body the receiver would take: each case changes one thing about it.
        let content = |patch: &dyn Fn(&mut serde_json::Value)| {
            let mut body = serde_json::json!({
                "op": "content", "v": 1, "to": to, "thread": "t", "message": "m-x",
                "intent": {"kind": "text"}, "mode": "Steer",
                "from_incarnation": hex::encode([7_u8; 16]),
                "to_incarnation": inc, "grant": grant,
                "lifetime_ms": 60_000, "body": "hi"
            });
            patch(&mut body);
            body
        };
        let cases = [
            ("unknown op", serde_json::json!({"op": "teleport", "v": 1})),
            (
                "future version",
                content(&|b| b["v"] = serde_json::json!(2)),
            ),
            (
                "no item lifetime",
                content(&|b| {
                    b.as_object_mut().unwrap().remove("lifetime_ms");
                }),
            ),
            (
                "a lifetime that is not a number",
                content(&|b| b["lifetime_ms"] = serde_json::json!("forever")),
            ),
            (
                "unknown field",
                content(&|b| b["admin"] = serde_json::json!(true)),
            ),
            (
                "wrong receiver",
                content(&|b| b["to"] = serde_json::json!(hq.peer.as_str())),
            ),
            (
                "unknown intent",
                content(&|b| b["intent"] = serde_json::json!({"kind": "command"})),
            ),
            ("not an object", serde_json::json!("approved")),
        ];
        for (n, (name, body)) in cases.into_iter().enumerate() {
            let envelope = signed(1, n as u64 + 1, Vec::new(), body);
            let handled = srv.wire.handle(hq.peer.clone(), envelope, wall_ms()).await;
            assert!(
                matches!(handled.settle, Settle::Rollback),
                "{name}: nothing was taken"
            );
            assert!(
                matches!(
                    handled.reply.outcome,
                    FrameOutcome::Refused(FrameRefusal::Malformed)
                ),
                "{name}: {:?}",
                handled.reply
            );
        }
        assert_eq!(srv.consent.calls(), 0, "no consent card for any of them");
        // The shapes it does know round-trip unchanged.
        let hello: Frame = serde_json::from_value(serde_json::json!({
            "op": "hello", "v": 1, "to": to
        }))
        .expect("hello decodes");
        assert_eq!(
            serde_json::to_value(&hello).unwrap(),
            serde_json::json!({"op": "hello", "v": 1, "to": to})
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_signed_frame_presented_twice_is_refused_by_the_replay_window() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (sent, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "once only",
        )
        .await;
        let content = hq
            .out
            .envelopes
            .lock()
            .iter()
            .rfind(|e| e.body["op"] == "content")
            .cloned()
            .expect("captured");
        // Present the exact signed bytes again, as an observer replaying them.
        let (responder, answer) = FrameResponder::channel();
        hq.out
            .to
            .send(InboundFrame {
                envelope: content,
                peer_id: hq.peer.clone(),
                responder: Some(responder),
            })
            .await
            .unwrap();
        let reply = tokio::time::timeout(BOUND, answer).await.unwrap().unwrap();
        assert!(matches!(
            reply.outcome,
            FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch)
        ));
        assert_eq!(srv.consent.calls(), 1, "no second consent card");
        let key = item_key(&hq, &sent.message);
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Queued)
        );
        // The answer slot of a hello is bounded and carries only the offer.
        let offer = Answer::Offer {
            v: WIRE_VERSION,
            to: hq.peer.as_str().to_owned(),
            incarnation: srv.host.incarnation(),
            grant: srv.host.paired(&hq.peer).await.expect("paired").grant,
        };
        assert!(serde_json::to_string(&offer).unwrap().len() < 384);
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_cannot_make_this_host_send_to_a_third_party_by_asking_to_reply_elsewhere() {
    tokio::time::timeout(BOUND, async {
        // A reply names its parent; the link refuses a reply whose parent was asked by
        // someone other than the peer it is addressed to.
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (_, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "question",
        )
        .await;
        let (mut handle, _) = srv.host.reply_wanted().remove(0);
        handle.asker = Principal::Paired {
            peer: peer_of(77),
            pair_generation: 1,
        };
        let result = srv
            .link
            .submit_request(request(
                &hq,
                DeliveryIntent::Reply(handle),
                DeliveryMode::Steer,
                "redirected",
            ))
            .await;
        assert_eq!(
            result.err(),
            Some(SubmitError::NotSent(NotSentReason::Preflight))
        );
        assert_eq!(srv.out.count("content"), 0);
    })
    .await
    .expect("bounded");
}

// ---- end to end over real QUIC, with the exchange recorded ---------------------------------

use rustain::adapters::iroh::{IrohPeerTransport, derive_peer_endpoint_identity};
use rustain::domain::models::RelayMode;

/// Wraps the real transport and records every envelope written and the verdict
/// that came back, exactly as the production code saw them.
struct Tap {
    label: &'static str,
    inner: Arc<IrohPeerTransport>,
    log: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
}

#[async_trait]
impl PeerTransport for Tap {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        self.inner.local_address()
    }

    async fn dial(&self, peer: &PeerId) -> Result<(), PeerTransportError> {
        self.inner.dial(peer).await
    }

    async fn send_to(
        &self,
        peer: &PeerId,
        envelope: AgentEnvelope<serde_json::Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let written = serde_json::to_value(&envelope).expect("envelope");
        let verdict = self.inner.send_to(peer, envelope).await?;
        let outcome = match verdict.outcome() {
            FrameOutcome::Accepted => "accepted".to_owned(),
            FrameOutcome::Refused(class) => {
                format!(
                    "refused:{}",
                    serde_json::to_value(class).unwrap().as_str().unwrap_or("?")
                )
            }
            FrameOutcome::Unanswered => "unanswered".to_owned(),
        };
        self.log.lock().push(serde_json::json!({
            "from": self.label,
            "envelope": written,
            "verdict": {
                "outcome": outcome,
                "answer": verdict.answer(),
                "expected": verdict.expected.as_ref().map(|at| serde_json::json!({
                    "next_sequence": at.next_sequence,
                    "prev_hash": hex::encode(&at.prev_hash),
                })),
            }
        }));
        Ok(verdict)
    }

    fn inbound(&self) -> Result<mpsc::Receiver<InboundFrame>, PeerTransportError> {
        self.inner.inbound()
    }

    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        self.inner.shutdown().await
    }
}

struct Quic {
    hq: Node,
    srv: Node,
    log: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    hq_tap: Arc<Tap>,
}

async fn quic(hq: Spec, srv: Spec) -> Quic {
    let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let bind = |seed: u8| async move {
        Arc::new(
            IrohPeerTransport::bind(
                signing_key(seed).to_bytes(),
                HashMap::new(),
                &RelayMode::Disabled,
            )
            .await
            .expect("bind"),
        )
    };
    let (t_hq, t_srv) = (bind(hq.seed).await, bind(srv.seed).await);
    let (id_hq, id_srv) = (peer_of(hq.seed), peer_of(srv.seed));
    for (id, seed) in [(&id_hq, hq.seed), (&id_srv, srv.seed)] {
        assert_eq!(
            derive_peer_endpoint_identity(&signing_key(seed).verifying_key().to_bytes())
                .unwrap()
                .peer_id,
            *id
        );
    }
    t_hq.stage_route(&id_srv, &t_srv.local_address().unwrap())
        .await
        .expect("route to srv");
    t_srv
        .stage_route(&id_hq, &t_hq.local_address().unwrap())
        .await
        .expect("route to hq");
    let tap = |label, inner: &Arc<IrohPeerTransport>| {
        Arc::new(Tap {
            label,
            inner: Arc::clone(inner),
            log: Arc::clone(&log),
        })
    };
    let (hq_tap, srv_tap) = (tap("hq", &t_hq), tap("srv", &t_srv));
    let dummy = |from: PeerId| Loop::new(from, mpsc::channel(1).0);
    let hq_in = t_hq.inbound().expect("hq inbound");
    let srv_in = t_srv.inbound().expect("srv inbound");
    let hq_node = node(
        hq,
        hq_in,
        dummy(id_hq),
        hq_tap.clone() as Arc<dyn PeerTransport>,
    )
    .await;
    let srv_node = node(
        srv,
        srv_in,
        dummy(id_srv),
        srv_tap as Arc<dyn PeerTransport>,
    )
    .await;
    Quic {
        hq: hq_node,
        srv: srv_node,
        log,
        hq_tap,
    }
}

/// Append the frames recorded since the last call, labelled with `case`.
fn drain(quic: &Quic, case: &str, into: &mut Vec<serde_json::Value>) {
    for mut entry in quic.log.lock().drain(..) {
        entry["case"] = serde_json::json!(case);
        into.push(entry);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_real_quic_the_conversation_negotiates_asks_answers_and_reports_each_boundary() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut captured = Vec::new();

        // Ask, queued, then the answer back: every receipt is the receiver's own.
        let q = quic(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (ask, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "what is the fact only you can read?",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        let (handle, _) = q.srv.host.reply_wanted().remove(0);
        let (reply, events) = send_and_settle(
            &q.srv,
            &q.hq,
            DeliveryIntent::Reply(handle),
            DeliveryMode::Steer,
            "the fact is 42",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        let asked =
            q.hq.link
                .observe(&ask.attempt, 0, Duration::from_secs(5))
                .await
                .unwrap();
        assert!(
            asked
                .events
                .iter()
                .any(|e| e.receipt == DeliveryReceipt::Answered(reply.message.clone()))
        );
        drain(&q, "ask-reply-answered", &mut captured);
        // The same signed content frame presented again over the same connection.
        let content = captured
            .iter()
            .rfind(|e| e["from"] == "hq" && e["envelope"]["body"]["op"] == "content")
            .map(|e| e["envelope"].clone())
            .unwrap();
        let replayed: AgentEnvelope<serde_json::Value> = serde_json::from_value(content).unwrap();
        let verdict = q
            .hq_tap
            .send_to(&q.srv.peer, replayed)
            .await
            .expect("replayed frame is answered");
        assert_eq!(
            verdict.outcome(),
            FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch)
        );
        assert!(
            verdict.expected.is_some(),
            "the receiver names the position it will accept"
        );
        drain(&q, "replayed-content", &mut captured);
        drop(q);

        // Unsolicited content holds; a consent decline is a typed refusal; interrupt is not implied.
        let mut hold = Spec::new(2, "hq", 1);
        hold.policy = Some("hold");
        let q = quic(Spec::new(1, "srv", 2), hold).await;
        let (_, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "unsolicited",
        )
        .await;
        assert!(matches!(last(&events), DeliveryReceipt::Held(_)));
        let (_, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Text,
            DeliveryMode::Hold,
            "explicit hold",
        )
        .await;
        assert!(matches!(last(&events), DeliveryReceipt::Held(_)));
        drain(&q, "held", &mut captured);
        drop(q);

        let mut decline = Spec::new(2, "hq", 1);
        decline.consent = Consent::new(VerifiedPeerConsent::Decline);
        let q = quic(Spec::new(1, "srv", 2), decline).await;
        let (_, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "declined",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)
        );
        drain(&q, "consent-declined", &mut captured);
        drop(q);

        let q = quic(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (_, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Text,
            DeliveryMode::Interrupt,
            "stop",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Refused(RefusalReason::InterruptNotPermitted)
        );
        drain(&q, "interrupt-not-permitted", &mut captured);
        drop(q);

        // Consent that settles after the sender was told `unavailable`: unknown, then a late receipt frame.
        let mut slow = Spec::new(2, "hq", 1);
        slow.consent = Consent::gated(VerifiedPeerConsent::Accept);
        slow.deadline = Duration::from_millis(400);
        let consent = slow.consent.clone();
        let q = quic(Spec::new(1, "srv", 2), slow).await;
        let (sent, events) = send_and_settle(
            &q.hq,
            &q.srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "late",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        consent.answer_card();
        let late =
            q.hq.link
                .observe(&sent.attempt, events.len(), Duration::from_secs(20))
                .await
                .unwrap();
        assert_eq!(
            late.events,
            [Observed {
                receipt: DeliveryReceipt::Queued,
                late: true
            }]
        );
        // The receipt frame's own verdict is logged just after the sender applied it.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !q
                .log
                .lock()
                .iter()
                .any(|entry| entry["envelope"]["body"]["op"] == "receipt")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the receipt frame was written");
        drain(&q, "late-settling-unavailable-then-receipt", &mut captured);
        drop(q);

        // Revoked between negotiation and content: a fresh admission denial.
        let q = quic(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let dest = q.hq.link.negotiate(&q.srv.peer).await.unwrap();
        Pairings::for_workspace(&q.srv.dir).revoke("hq").unwrap();
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t-rev").unwrap(),
            message: MessageId::parse("m-rev").unwrap(),
            mode: DeliveryMode::Steer,
            origin: Origin::local(LocalAuthor::Writer, q.hq.local.clone()),
            source_incarnation: q.hq.host.incarnation(),
            destination: dest.clone(),
            body: "after revoke".into(),
        })
        .unwrap();
        let attempt =
            q.hq.link
                .submit(&SendHandle::authorize(dest), item)
                .await
                .unwrap();
        let seen =
            q.hq.link
                .observe(&attempt, 0, Duration::from_secs(20))
                .await
                .unwrap();
        assert_eq!(
            seen.events[0].receipt,
            DeliveryReceipt::Refused(RefusalReason::NotAdmitted)
        );
        drain(&q, "revoked-after-negotiation", &mut captured);
        drop(q);

        // Frames this build does not know, as the first frame of a fresh feed.
        let q = quic(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let to = q.srv.peer.as_str().to_owned();
        for (case, body) in [
            ("unknown-op", serde_json::json!({"op": "teleport", "v": 1})),
            (
                "future-version",
                serde_json::json!({"op": "hello", "v": 2, "to": to}),
            ),
        ] {
            let envelope = signed(1, 1, Vec::new(), body);
            let verdict = q
                .hq_tap
                .send_to(&q.srv.peer, envelope)
                .await
                .expect("answered");
            assert_eq!(
                verdict.outcome(),
                FrameOutcome::Refused(FrameRefusal::Malformed),
                "{case}"
            );
            drain(&q, case, &mut captured);
        }
        drop(q);

        // A receiver that never bound a front door, and a peer that is not a pairing.
        let mut cold = Spec::new(2, "hq", 1);
        cold.bind_wire = false;
        let q = quic(Spec::new(1, "srv", 2), cold).await;
        assert!(q.hq.link.negotiate(&q.srv.peer).await.is_err());
        drain(&q, "cold-receiver-hello", &mut captured);
        drop(q);
        let mut legacy = Spec::new(2, "hq", 1);
        legacy.paired = false;
        let q = quic(Spec::new(1, "srv", 2), legacy).await;
        assert!(q.hq.link.negotiate(&q.srv.peer).await.is_err());
        drain(&q, "unpaired-receiver-hello", &mut captured);
        drop(q);

        if let Ok(path) = std::env::var("S263_CAPTURE_OUT") {
            let lines: Vec<String> = captured
                .iter()
                .map(|e| serde_json::to_string(e).unwrap())
                .collect();
            std::fs::write(path, lines.join("\n") + "\n").expect("write the capture");
        }
        assert!(captured.len() >= 20, "{}", captured.len());
    })
    .await
    .expect("bounded");
}

/// Capture harness, not part of the suite: dials a REAL `rustain daemon` that was
/// started with this key pinned and no conversation composed (the default), and
/// records what it answers. Run by hand with `S263_REAL_DAEMON_ADDR` (the
/// daemon's `self.address` from `.rustain/p2p-reach.json`) and optionally
/// `S263_CAPTURE_OUT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "capture harness: needs a running daemon (S263_REAL_DAEMON_ADDR)"]
async fn a_real_default_daemon_refuses_every_conversation_frame_and_binds_nothing() {
    let Ok(address) = std::env::var("S263_REAL_DAEMON_ADDR") else {
        panic!("S263_REAL_DAEMON_ADDR is not set");
    };
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &address)
        .expect("address is base64url");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("address json");
    let daemon_key = hex::decode(json["id"].as_str().expect("id")).expect("hex id");
    let daemon = PeerId::from_public_key(&daemon_key).expect("daemon peer id");
    let transport = Arc::new(
        IrohPeerTransport::bind(
            signing_key(1).to_bytes(),
            HashMap::new(),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind"),
    );
    transport
        .stage_route(&daemon, &PeerAddress::from_bytes(bytes).expect("address"))
        .await
        .expect("route");
    let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tap = Tap {
        label: "hq",
        inner: Arc::clone(&transport),
        log: Arc::clone(&log),
    };
    let to = daemon.as_str().to_owned();
    for (case, body) in [
        (
            "real-daemon-hello",
            serde_json::json!({"op": "hello", "v": 1, "to": to}),
        ),
        (
            "real-daemon-content",
            serde_json::json!({
                "op": "content", "v": 1, "to": to, "thread": "t-1", "message": "m-1",
                "intent": {"kind": "text"}, "mode": "Steer",
                "from_incarnation": hex::encode([1_u8; 16]),
                "to_incarnation": hex::encode([2_u8; 16]), "body": "hello"
            }),
        ),
    ] {
        // Each frame is refused before it is taken, so the first feed position is reusable.
        let envelope = signed(1, 1, Vec::new(), body);
        let verdict = tokio::time::timeout(BOUND, tap.send_to(&daemon, envelope))
            .await
            .expect("bounded")
            .expect("the daemon answered");
        assert_eq!(
            verdict.outcome(),
            FrameOutcome::Refused(FrameRefusal::Malformed),
            "{case}: a default daemon takes no conversation frame"
        );
        assert!(verdict.answer().is_none(), "{case}");
        for entry in log.lock().iter_mut() {
            entry["case"] = serde_json::json!(case);
        }
        if let Ok(path) = std::env::var("S263_CAPTURE_OUT") {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("capture file");
            for entry in log.lock().drain(..) {
                writeln!(file, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
            }
        }
        log.lock().clear();
    }
}

// ---- review fixes: ordered evidence, bounded events, no asserted answer ----------------------

async fn events_of(hq: &Node, sent: &rustain::adapters::rap::Submitted) -> Vec<Observed> {
    hq.link
        .observe(&sent.attempt, 0, Duration::from_millis(50))
        .await
        .expect("tracked")
        .events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipts_are_ordered_deduplicated_bounded_and_a_peer_cannot_assert_an_answer() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (sent, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "plain text",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        let srv_grant = srv.host.paired(&hq.peer).await.expect("paired").grant;
        let receipt_of = |receipt: DeliveryReceipt| ReceiptBody {
            v: WIRE_VERSION,
            to: hq.peer.as_str().to_owned(),
            thread: sent.thread.clone(),
            message: sent.message.clone(),
            from_incarnation: srv.host.incarnation(),
            to_incarnation: hq.host.incarnation(),
            grant: srv_grant.clone(),
            receipt,
        };

        // A repeat of the milestone the verdict already gave is a genuine frame that
        // changes, persists and publishes nothing.
        assert!(
            srv.link
                .send_receipt(&hq.peer, receipt_of(DeliveryReceipt::Queued))
                .await
        );
        assert_eq!(events_of(&hq, &sent).await.len(), 1);
        // A stronger milestone advances it once; repeats and weaker ones do not.
        assert!(
            srv.link
                .send_receipt(&hq.peer, receipt_of(DeliveryReceipt::Admitted))
                .await
        );
        assert!(
            srv.link
                .send_receipt(&hq.peer, receipt_of(DeliveryReceipt::Admitted))
                .await
        );
        assert!(
            srv.link
                .send_receipt(&hq.peer, receipt_of(DeliveryReceipt::Queued))
                .await
        );
        let events = events_of(&hq, &sent).await;
        assert_eq!(
            events.iter().map(|e| e.receipt.clone()).collect::<Vec<_>>(),
            vec![DeliveryReceipt::Queued, DeliveryReceipt::Admitted]
        );
        // The answering peer cannot declare the asker's local outcome.
        assert!(
            !srv.link
                .send_receipt(
                    &hq.peer,
                    receipt_of(DeliveryReceipt::Answered(
                        MessageId::parse("m-forged").unwrap()
                    ))
                )
                .await,
            "an asserted answer is refused on the wire"
        );
        assert!(
            !events_of(&hq, &sent)
                .await
                .iter()
                .any(|e| matches!(e.receipt, DeliveryReceipt::Answered(_)))
        );

        // A peer that keeps alternating same-rank milestones (`queued`/`held`: a wake
        // limit parking work, a writer releasing it) is believed a bounded number of
        // times, so it cannot grow one attempt's events (or its durable rewrites)
        // without bound.
        let (flood, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "flooded",
        )
        .await;
        let held = DeliveryReceipt::Held(
            rustain::domain::models::conversation_delivery::HeldReason::ExplicitHold,
        );
        for round in 0..60 {
            let next = if round % 2 == 0 {
                held.clone()
            } else {
                DeliveryReceipt::Queued
            };
            let flooded = ReceiptBody {
                v: WIRE_VERSION,
                to: hq.peer.as_str().to_owned(),
                thread: flood.thread.clone(),
                message: flood.message.clone(),
                from_incarnation: srv.host.incarnation(),
                to_incarnation: hq.host.incarnation(),
                grant: srv_grant.clone(),
                receipt: next,
            };
            srv.link.send_receipt(&hq.peer, flooded).await;
        }
        let flooded = events_of(&hq, &flood).await.len();
        assert!(
            (2..=5).contains(&flooded),
            "a legitimate queued->held shift lands, a flood of flips stops at the bound: {flooded}"
        );
        // ... and the flood has not used up room that stronger evidence needs.
        let admitted = ReceiptBody {
            v: WIRE_VERSION,
            to: hq.peer.as_str().to_owned(),
            thread: flood.thread.clone(),
            message: flood.message.clone(),
            from_incarnation: srv.host.incarnation(),
            to_incarnation: hq.host.incarnation(),
            grant: srv_grant.clone(),
            receipt: DeliveryReceipt::Admitted,
        };
        assert!(srv.link.send_receipt(&hq.peer, admitted).await);
        assert_eq!(
            events_of(&hq, &flood)
                .await
                .last()
                .map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Admitted)
        );
    })
    .await
    .expect("bounded");
}

// ---- review fixes: an open consent card neither suspends other frames nor piles up ---------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_consent_card_neither_suspends_the_peers_other_frames_nor_piles_up_unbounded() {
    tokio::time::timeout(BOUND, async {
        let mut slow = Spec::new(2, "hq", 1);
        slow.consent = Consent::gated(VerifiedPeerConsent::Accept);
        slow.deadline = Duration::from_millis(300);
        let consent = slow.consent.clone();
        let (hq, srv) = rig(Spec::new(1, "srv", 2), slow).await;
        let (_, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "first",
        )
        .await;
        assert_eq!(
            last(&events),
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        assert_eq!(consent.calls(), 1);
        // The card is still open, yet the same peer's next frame is not refused as
        // "pending": its replay position was settled when the decision was parked.
        hq.link
            .negotiate(&srv.peer)
            .await
            .expect("other frames pass while the card is open");

        // Parked decisions are bounded per peer: past the bound a frame is answered
        // `unavailable` before any further card opens.
        for n in 0..5 {
            let (_, events) = send_and_settle(
                &hq,
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                &format!("more {n}"),
            )
            .await;
            assert_eq!(
                last(&events),
                DeliveryReceipt::Unknown(LastConfirmed::Nothing)
            );
        }
        assert_eq!(consent.calls(), 4, "no card past the per-peer bound");
        consent.answer_card();
    })
    .await
    .expect("bounded");
}

// ---- review fixes: tracking follows the observation horizon ----------------------------------

/// A second sender for `from`'s identity, on its own store and an injectable wall clock.
fn extra_link(
    from: &Node,
    seed: u8,
    store: Arc<dyn AttemptStore>,
    clock: &Arc<AtomicI64>,
    limit: usize,
) -> Arc<ConversationLink> {
    let reader = Arc::clone(clock);
    ConversationLink::with_tracking_limit(
        from.out.clone() as Arc<dyn PeerTransport>,
        AgentSigner::from_signing_key(signing_key(seed)),
        from.host.clone() as Arc<dyn ConversationHost>,
        store,
        move || reader.load(Ordering::SeqCst),
        limit,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracking_follows_the_observation_horizon_never_the_terminal_flag() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let clock = Arc::new(AtomicI64::new(wall_ms()));
        let store_dir = tempfile::tempdir().expect("store dir");
        let link = extra_link(
            &hq,
            1,
            Arc::new(FileAttemptStore::open(store_dir.path()).expect("store")),
            &clock,
            2,
        );
        let send = |text: &str| {
            link.submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                text,
            ))
        };
        let first = send("one").await.expect("first");
        let second = send("two").await.expect("second");
        for sent in [&first, &second] {
            let seen = link
                .observe(&sent.attempt, 0, Duration::from_secs(20))
                .await
                .expect("tracked");
            assert_eq!(seen.events[0].receipt, DeliveryReceipt::Queued);
        }
        // Two live sends fill the tracking; none is evicted to make room.
        assert_eq!(
            send("three").await.err(),
            Some(SubmitError::NotSent(NotSentReason::StoreFull))
        );

        // Past the horizon a queued send ends as unknown(queued), its late evidence is
        // no longer taken, and its slot is free again.
        clock.fetch_add(
            i64::try_from(OBSERVE_HORIZON_MS).expect("fits") + 1,
            Ordering::SeqCst,
        );
        let ended = link
            .observe(&first.attempt, 1, Duration::from_millis(50))
            .await
            .expect("tracked");
        assert_eq!(
            ended.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Unknown(LastConfirmed::Queued))
        );
        assert!(ended.terminal);
        assert!(
            !link.apply_receipt(
                &srv.peer,
                &ReceiptBody {
                    v: WIRE_VERSION,
                    to: link.local_peer().as_str().to_owned(),
                    thread: first.thread.clone(),
                    message: first.message.clone(),
                    from_incarnation: srv.host.incarnation(),
                    to_incarnation: hq.host.incarnation(),
                    grant: srv.host.paired(&hq.peer).await.expect("paired").grant,
                    receipt: DeliveryReceipt::Admitted,
                }
            ),
            "evidence past the horizon is refused"
        );
        let third = send("three").await.expect("a slot is free again");
        // This sender's clock now runs far ahead of the receiver's, so the signed
        // validity exceeds what the receiver will honour: refused as malformed (an
        // `unknown` for the sender), never accepted with a shorter horizon.
        let seen = link
            .observe(&third.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            seen.events[0].receipt,
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        );
        assert_eq!(
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&item_key(&hq, &third.message))),
            None
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_reply_retires_only_the_marker_of_the_ask_it_answers() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let (first, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "first question",
        )
        .await;
        let (second, _) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Ask(AskAddressee::Agent),
            DeliveryMode::Steer,
            "second question",
        )
        .await;
        let wanted = srv.host.reply_wanted();
        assert_eq!(wanted.len(), 2);
        let second_handle = wanted
            .iter()
            .find(|(handle, _)| handle.message == second.message)
            .map(|(handle, _)| handle.clone())
            .expect("open ask");
        let (_, events) = send_and_settle(
            &srv,
            &hq,
            DeliveryIntent::Reply(second_handle),
            DeliveryMode::Steer,
            "answer to the second",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);
        let still_wanted = srv.host.reply_wanted();
        assert_eq!(
            still_wanted
                .iter()
                .map(|(handle, _)| handle.message.clone())
                .collect::<Vec<_>>(),
            vec![first.message.clone()],
            "the answered ask's marker is gone and the other one stays"
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reopened_store_projects_recovered_attempts_as_history_that_no_evidence_can_change() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let store_dir = tempfile::tempdir().expect("store dir");
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t-old").unwrap(),
            message: MessageId::parse("m-old").unwrap(),
            mode: DeliveryMode::Steer,
            origin: Origin::local(LocalAuthor::Writer, hq.local.clone()),
            source_incarnation: SessionIncarnation::from_bytes([9; 16]),
            destination: rustain::domain::models::conversation_delivery::DestinationBinding {
                principal: Principal::Paired {
                    peer: srv.peer.clone(),
                    pair_generation: 1,
                },
                incarnation: SessionIncarnation::from_bytes([8; 16]),
                grant: None,
            },
            body: "from before the crash".to_owned(),
        })
        .unwrap();
        let id = AttemptId::parse("a-before-crash").unwrap();
        {
            let store = FileAttemptStore::open(store_dir.path()).expect("store");
            let now = u64::try_from(wall_ms()).unwrap();
            store
                .begin(
                    &AttemptRecord::begin(id.clone(), &item, now, now + 600_000),
                    now,
                )
                .expect("intent");
            store
                .update(&id, AttemptUpdate::Receipt(DeliveryReceipt::Queued))
                .expect("queued");
        }
        // The next process: the store recovers it as unknown(queued), and the link's
        // own observation shows that fact rather than an empty history.
        let clock = Arc::new(AtomicI64::new(wall_ms()));
        let link = extra_link(
            &hq,
            1,
            Arc::new(FileAttemptStore::open(store_dir.path()).expect("reopen")),
            &clock,
            8,
        );
        let seen = link
            .observe(&id, 0, Duration::from_millis(50))
            .await
            .expect("a recovered attempt is observable");
        assert_eq!(
            seen.events
                .iter()
                .map(|e| e.receipt.clone())
                .collect::<Vec<_>>(),
            vec![DeliveryReceipt::Unknown(LastConfirmed::Queued)]
        );
        assert!(seen.terminal);
        // It is history only: its session is gone, so no evidence can match it.
        assert!(!link.apply_receipt(
            &srv.peer,
            &ReceiptBody {
                v: WIRE_VERSION,
                to: link.local_peer().as_str().to_owned(),
                thread: ThreadId::parse("t-old").unwrap(),
                message: MessageId::parse("m-old").unwrap(),
                from_incarnation: SessionIncarnation::from_bytes([8; 16]),
                to_incarnation: SessionIncarnation::from_bytes([9; 16]),
                grant: GrantId::parse("g-old").unwrap(),
                receipt: DeliveryReceipt::Admitted,
            }
        ));
    })
    .await
    .expect("bounded");
}

// ---- CE-263-02 / stale send authority --------------------------------------------------------

fn item_to(
    from: &Node,
    dest: &rustain::domain::models::conversation_delivery::DestinationBinding,
    message: &str,
    body: &str,
) -> ConversationItem {
    ConversationItem::new(ItemParts {
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("t-auth").unwrap(),
        message: MessageId::parse(message).unwrap(),
        mode: DeliveryMode::Steer,
        origin: Origin::local(LocalAuthor::Writer, from.local.clone()),
        source_incarnation: from.host.incarnation(),
        destination: dest.clone(),
        body: body.to_owned(),
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_negotiated_before_this_sides_pairing_was_revoked_writes_nothing() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let dest = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        assert!(dest.grant.is_some(), "the offer names the receiver's grant");
        // This side's own pairing is revoked after the handle was minted.
        Pairings::for_workspace(&hq.dir).revoke("srv").unwrap();
        let outcome = hq
            .link
            .submit(
                &SendHandle::authorize(dest.clone()),
                item_to(&hq, &dest, "m-stale", "after my own revoke"),
            )
            .await;
        assert_eq!(
            outcome,
            Err(SubmitError::NotSent(NotSentReason::NotAuthorized))
        );
        assert_eq!(hq.out.count("content"), 0, "nothing was written");
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_queued_behind_another_frame_decides_again_before_its_write() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let dest = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        // The first content frame holds the peer's lane open in the transport.
        hq.out.hold_next_content.store(true, Ordering::SeqCst);
        let first = hq
            .link
            .submit(
                &SendHandle::authorize(dest.clone()),
                item_to(&hq, &dest, "m-first", "in flight"),
            )
            .await
            .expect("the first send was authorized");
        hq.out.reached.notified().await;
        // The second is authorized now, then waits for the lane.
        let second = hq
            .link
            .submit(
                &SendHandle::authorize(dest.clone()),
                item_to(&hq, &dest, "m-second", "queued behind it"),
            )
            .await
            .expect("the second send was authorized");
        // The revoke returns while it waits; the frame already in flight may finish.
        Pairings::for_workspace(&hq.dir).revoke("srv").unwrap();
        hq.out.released.notify_one();
        let seen = hq
            .link
            .observe(&second, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            seen.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::NotSent(NotSentReason::NotAuthorized))
        );
        assert_eq!(
            hq.out.count("content"),
            1,
            "only the in-flight frame was written"
        );
        let _ = first;
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_signed_for_a_replaced_grant_is_declined_before_any_effect() {
    tokio::time::timeout(BOUND, async {
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let dest = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        // The receiver's operator revokes and re-pairs the same key: a different grant.
        Pairings::for_workspace(&srv.dir).revoke("hq").unwrap();
        pair(
            &srv.dir,
            Hex([77; 16]),
            "hq",
            signing_key(1).verifying_key().to_bytes(),
        );
        assert_ne!(
            srv.host.paired(&hq.peer).await.expect("re-paired").grant,
            dest.grant.clone().expect("negotiated under a grant")
        );
        let attempt = hq
            .link
            .submit(
                &SendHandle::authorize(dest.clone()),
                item_to(&hq, &dest, "m-old-grant", "signed for the old grant"),
            )
            .await
            .expect("submitted");
        let seen = hq
            .link
            .observe(&attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert_eq!(
            seen.events.last().map(|e| e.receipt.clone()),
            Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
        );
        assert_eq!(srv.consent.calls(), 0, "no card opened for it");
        assert_eq!(
            srv.receiver.with_mailbox(|mailbox| mailbox
                .receipt_of(&item_key(&hq, &MessageId::parse("m-old-grant").unwrap()))),
            None,
            "nothing reached the mailbox"
        );
    })
    .await
    .expect("bounded");
}

// ---- CE-263-01: one qualified current pairing, at the real conversation ingress --------------
//
// The receiver (`srv`) answers from its real workspace: the real pairing ledger, roster and saved
// routes through the typed union decision (`WorkspaceGrantAuthority`), never a scripted answer.
// The sender's hello and content frames cross the real `IrohPeerIngress` verifier and
// `ConversationWire`. A raw operator pin or a matching key alone is not a pairing.

#[derive(Clone, Copy, Debug)]
enum Standing {
    /// A ceremony is recorded, nothing proved.
    Pending,
    /// The proof is in flight: proving intent recorded, not promoted.
    Proving,
    /// A record an earlier build committed on the votes alone: a matching pin, no evidence.
    LegacyUnproven,
    Revoked,
    /// The alias is now another key's pairing.
    Replaced,
    /// The operator roster pins the pairing's alias to another key.
    Conflicting,
    Unreadable,
}

const STANDINGS: [Standing; 7] = [
    Standing::Pending,
    Standing::Proving,
    Standing::LegacyUnproven,
    Standing::Revoked,
    Standing::Replaced,
    Standing::Conflicting,
    Standing::Unreadable,
];

fn pin_text(alias: &str, key: [u8; 32]) -> String {
    let x = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, key);
    format!(
        r#"{{"listen":true,"agents":{{"{alias}":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}}}}}"#
    )
}

/// Take a workspace that holds the qualified pairing `alias` = `key` to `standing`.
fn enter(dir: &std::path::Path, alias: &str, key: [u8; 32], standing: Standing) {
    let journal = Pairings::for_workspace(dir);
    let other = signing_key(9).verifying_key().to_bytes();
    let ceremony = Hex([91; 16]);
    match standing {
        Standing::Revoked => {
            journal.revoke(alias).expect("revoke");
        }
        Standing::Replaced => {
            journal.revoke(alias).expect("revoke");
            pair(dir, Hex([92; 16]), alias, other);
        }
        Standing::Pending | Standing::Proving | Standing::LegacyUnproven => {
            journal.revoke(alias).expect("revoke");
            journal
                .begin_pending(ceremony, alias, Hex(key))
                .expect("pending");
            match standing {
                Standing::Proving => {
                    journal.begin_proving(&ceremony).expect("proving");
                }
                Standing::LegacyUnproven => {
                    let ledger = dir.join(".rustain/p2p-pairing.json");
                    let text = std::fs::read_to_string(&ledger).expect("ledger");
                    std::fs::write(&ledger, text.replace("\"Pending\"", "\"Committed\""))
                        .expect("legacy record");
                    std::fs::write(dir.join(".rustain/p2p.json"), pin_text(alias, key))
                        .expect("matching pin");
                }
                _ => {}
            }
        }
        Standing::Conflicting => {
            std::fs::write(dir.join(".rustain/p2p.json"), pin_text(alias, other))
                .expect("conflicting pin");
        }
        Standing::Unreadable => {
            std::fs::write(dir.join(".rustain/p2p-pairing.json"), "{not a ledger")
                .expect("damaged ledger");
        }
    }
}

fn nothing_took_effect(srv: &Node, hq: &Node, message: &str) {
    assert_eq!(srv.consent.calls(), 0, "no consent card opened");
    assert_eq!(
        srv.receiver.with_mailbox(
            |mailbox| mailbox.receipt_of(&item_key(hq, &MessageId::parse(message).unwrap()))
        ),
        None,
        "nothing reached the mailbox"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_qualified_current_pairing_opens_a_conversation_at_the_real_ingress() {
    tokio::time::timeout(Duration::from_secs(240), async {
        // Positive control: the one qualified, current pairing.
        let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
        let paired = srv
            .host
            .paired(&hq.peer)
            .await
            .expect("a qualified pairing");
        assert_eq!(paired.alias, "hq");
        let dest = hq.link.negotiate(&srv.peer).await.expect("negotiated");
        assert_eq!(dest.grant, Some(paired.grant));
        let (_, events) = send_and_settle(
            &hq,
            &srv,
            DeliveryIntent::Text,
            DeliveryMode::Steer,
            "positive",
        )
        .await;
        assert_eq!(last(&events), DeliveryReceipt::Queued);

        // Each state, before the first frame: the hello reaches the real ingress and no
        // offer comes back.
        for standing in STANDINGS {
            let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
            enter(
                &srv.dir,
                "hq",
                signing_key(1).verifying_key().to_bytes(),
                standing,
            );
            assert!(
                srv.host.paired(&hq.peer).await.is_none(),
                "{standing:?}: the decision still qualified the peer"
            );
            assert_eq!(
                hq.link.negotiate(&srv.peer).await.err(),
                Some(NotSentReason::Preflight),
                "{standing:?}"
            );
            assert_eq!(
                hq.out.ops(),
                ["hello"],
                "{standing:?}: it reached the ingress"
            );
            assert_eq!(srv.consent.calls(), 0, "{standing:?}");
        }

        // Each state after a successful negotiation: the content frame signed for the
        // grant the offer named is refused with no card and no mailbox effect.
        for standing in STANDINGS {
            let (hq, srv) = rig(Spec::new(1, "srv", 2), Spec::new(2, "hq", 1)).await;
            let dest = hq.link.negotiate(&srv.peer).await.expect("negotiated");
            enter(
                &srv.dir,
                "hq",
                signing_key(1).verifying_key().to_bytes(),
                standing,
            );
            let attempt = hq
                .link
                .submit(
                    &SendHandle::authorize(dest.clone()),
                    item_to(&hq, &dest, "m-after", "after the pairing changed"),
                )
                .await
                .expect("submitted");
            let seen = hq
                .link
                .observe(&attempt, 0, Duration::from_secs(20))
                .await
                .expect("tracked");
            let receipt = last(&seen.events);
            assert!(
                matches!(
                    receipt,
                    DeliveryReceipt::Refused(_) | DeliveryReceipt::Unknown(LastConfirmed::Nothing)
                ),
                "{standing:?}: {receipt:?}"
            );
            assert_eq!(
                hq.out.count("content"),
                1,
                "{standing:?}: the frame was written"
            );
            nothing_took_effect(&srv, &hq, "m-after");
        }

        // A raw operator pin is not a pairing: admitted by the transport roster, never a
        // conversation.
        let mut pinned = Spec::new(2, "hq", 1);
        pinned.paired = false;
        let (hq, srv) = rig(Spec::new(1, "srv", 2), pinned).await;
        assert!(srv.host.paired(&hq.peer).await.is_none());
        assert_eq!(
            hq.link.negotiate(&srv.peer).await.err(),
            Some(NotSentReason::Preflight)
        );
        assert_eq!(srv.consent.calls(), 0);
    })
    .await
    .expect("bounded");
}

// ---- D-186: a paired message lives up to an hour, the frame stays valid for a minute ----------

/// The receiver's own clock, moved by hand. Returns it and a `Spec` for the receiving host.
fn receiver_on_a_hand_clock(policy: &'static str) -> (Arc<AtomicU64>, Spec) {
    let clock = Arc::new(AtomicU64::new(monotonic_ms()()));
    let mut spec = Spec::new(2, "hq", 1);
    spec.policy = Some(policy);
    spec.clock = Some(Arc::clone(&clock));
    (clock, spec)
}

/// What the receiver's mailbox still allows `message` from `hq`, measured from `start`.
fn item_left_ms(srv: &Node, hq: &Node, message: &str, start: u64) -> Option<u64> {
    let key = item_key(hq, &MessageId::parse(message).unwrap());
    srv.receiver
        .with_mailbox(|mailbox| mailbox.valid_until(&key))
        .map(|until| until.saturating_sub(start))
}

/// Hand-signed content from `hq` to `srv`, as a sender that is not this crate's link.
async fn content_frame(
    hq: &Node,
    srv: &Node,
    sequence: u64,
    prev_hash: Vec<u8>,
    message: &str,
    mode: &str,
    lifetime_ms: serde_json::Value,
) -> AgentEnvelope<serde_json::Value> {
    let grant = srv.host.paired(&hq.peer).await.expect("paired").grant;
    let body = serde_json::json!({
        "op": "content", "v": 1, "to": srv.peer.as_str(), "thread": "t-life",
        "message": message, "intent": {"kind": "text"}, "mode": mode,
        "from_incarnation": serde_json::to_value(hq.host.incarnation()).unwrap(),
        "to_incarnation": serde_json::to_value(srv.host.incarnation()).unwrap(),
        "grant": serde_json::to_value(&grant).unwrap(),
        "lifetime_ms": lifetime_ms,
        "body": "a long wait"
    });
    signed(1, sequence, prev_hash, body)
}

/// Present one envelope at `srv`'s real ingress as `hq`, and return the receiver's answer.
async fn present(hq: &Node, envelope: AgentEnvelope<serde_json::Value>) -> FrameReply {
    let (responder, answer) = FrameResponder::channel();
    hq.out
        .to
        .send(InboundFrame {
            envelope,
            peer_id: hq.peer.clone(),
            responder: Some(responder),
        })
        .await
        .unwrap();
    tokio::time::timeout(BOUND, answer).await.unwrap().unwrap()
}

/// A message that waits far longer than its frame was valid is still there, and a revoke
/// ends a waiting one at once, whatever life it has left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_message_outlives_its_frame_lapses_at_the_item_lifetime_and_a_revoke_ends_it_at_once()
 {
    tokio::time::timeout(BOUND, async {
        let (clock, hold) = receiver_on_a_hand_clock("hold");
        let (hq, srv) = rig(Spec::new(1, "srv", 2), hold).await;
        let wall = Arc::new(AtomicI64::new(wall_ms()));
        let store_dir = tempfile::tempdir().expect("store dir");
        let link = extra_link(
            &hq,
            1,
            Arc::new(FileAttemptStore::open(store_dir.path()).expect("store")),
            &wall,
            8,
        );
        let send = |text: &str| {
            link.submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                text,
            ))
        };
        let waits = send("waits").await.expect("submitted");
        let revoked = send("revoked").await.expect("submitted");
        for sent in [&waits, &revoked] {
            let seen = link
                .observe(&sent.attempt, 0, Duration::from_secs(20))
                .await
                .expect("tracked");
            assert!(
                matches!(last(&seen.events), DeliveryReceipt::Held(_)),
                "{seen:?}"
            );
        }
        let start = clock.load(Ordering::SeqCst);
        let key = item_key(&hq, &waits.message);
        let held = |srv: &Node| {
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key))
        };
        let left = item_left_ms(&srv, &hq, waits.message.as_str(), start).expect("held");
        assert!(
            (ITEM_LIFETIME_MS - 5_000..=ITEM_LIFETIME_MS).contains(&left),
            "the signed lifetime, not the frame's sixty seconds: {left} ms"
        );

        // Well past the frame's validity: still held.
        clock.store(start + 2 * FRAME_TTL_MS as u64, Ordering::SeqCst);
        assert_eq!(srv.receiver.retire_expired(), 0);
        assert!(matches!(held(&srv), Some(DeliveryReceipt::Held(_))));

        // A revoke ends the other waiting item at once, with an hour still to run.
        let gone = srv.receiver.revoke(&hq.peer, 1);
        assert_eq!(gone.len(), 2, "{gone:?}");
        assert_eq!(
            held(&srv),
            Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
        );
    })
    .await
    .expect("bounded");
}

/// Expiry at the cap, and the receipt that says so is taken by the sender's own record while it
/// still watches, and no longer once its horizon has passed. The receiver's deadline and the
/// publisher that tells the sender are driven by
/// `receipt_publisher::the_sender_of_a_waiting_paired_item_is_told_it_expired_at_its_deadline`;
/// this is the sender's half of the same path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_receipt_is_taken_by_the_senders_record_within_its_horizon_and_not_after() {
    tokio::time::timeout(BOUND, async {
        let (clock, hold) = receiver_on_a_hand_clock("hold");
        let (hq, srv) = rig(Spec::new(1, "srv", 2), hold).await;
        let wall = Arc::new(AtomicI64::new(wall_ms()));
        let store_dir = tempfile::tempdir().expect("store dir");
        let link = extra_link(
            &hq,
            1,
            Arc::new(FileAttemptStore::open(store_dir.path()).expect("store")),
            &wall,
            8,
        );
        let sent = link
            .submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                "waits",
            ))
            .await
            .expect("submitted");
        let late = link
            .submit_request(request(
                &srv,
                DeliveryIntent::Text,
                DeliveryMode::Steer,
                "late",
            ))
            .await
            .expect("submitted");
        let seen = link
            .observe(&sent.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        assert!(matches!(last(&seen.events), DeliveryReceipt::Held(_)));
        let late_seen = link
            .observe(&late.attempt, 0, Duration::from_secs(20))
            .await
            .expect("tracked");
        let start = clock.load(Ordering::SeqCst);
        let key = item_key(&hq, &sent.message);
        let receipt = |srv: &Node| {
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key))
        };
        let deadline = srv.receiver.next_deadline_ms().expect("it waits");

        clock.store(deadline - 1, Ordering::SeqCst);
        assert_eq!(srv.receiver.retire_expired(), 0, "not a millisecond early");
        assert!(matches!(receipt(&srv), Some(DeliveryReceipt::Held(_))));
        clock.store(deadline, Ordering::SeqCst);
        assert_eq!(
            srv.receiver.retire_expired(),
            2,
            "both wait to one deadline"
        );
        assert_eq!(
            receipt(&srv),
            Some(DeliveryReceipt::Refused(RefusalReason::Expired))
        );

        // The receiver's hour began when the frame arrived, after the sender began: the
        // sender's wall clock is at least a frame's validity further on when it is told.
        let told_at = i64::try_from(deadline - start).expect("fits") + FRAME_TTL_MS;
        wall.fetch_add(told_at, Ordering::SeqCst);
        assert!(link.apply_receipt(
            &srv.peer,
            &ReceiptBody {
                v: WIRE_VERSION,
                to: link.local_peer().as_str().to_owned(),
                thread: sent.thread.clone(),
                message: sent.message.clone(),
                from_incarnation: srv.host.incarnation(),
                to_incarnation: hq.host.incarnation(),
                grant: srv.host.paired(&hq.peer).await.expect("paired").grant,
                receipt: DeliveryReceipt::Refused(RefusalReason::Expired),
            }
        ));
        let after = link
            .observe(&sent.attempt, seen.events.len(), Duration::from_secs(5))
            .await
            .expect("tracked");
        assert_eq!(
            last(&after.events),
            DeliveryReceipt::Refused(RefusalReason::Expired)
        );

        // The sender's own horizon is a bound on attribution: past it the same receipt for
        // the other message is refused and that attempt ends as unknown(held).
        wall.fetch_add(
            i64::try_from(OBSERVE_HORIZON_MS).expect("fits") - told_at + 1,
            Ordering::SeqCst,
        );
        assert!(!link.apply_receipt(
            &srv.peer,
            &ReceiptBody {
                v: WIRE_VERSION,
                to: link.local_peer().as_str().to_owned(),
                thread: late.thread.clone(),
                message: late.message.clone(),
                from_incarnation: srv.host.incarnation(),
                to_incarnation: hq.host.incarnation(),
                grant: srv.host.paired(&hq.peer).await.expect("paired").grant,
                receipt: DeliveryReceipt::Refused(RefusalReason::Expired),
            }
        ));
        let ended = link
            .observe(
                &late.attempt,
                late_seen.events.len(),
                Duration::from_millis(50),
            )
            .await
            .expect("tracked");
        assert_eq!(
            last(&ended.events),
            DeliveryReceipt::Unknown(LastConfirmed::Held)
        );
    })
    .await
    .expect("bounded");
}

/// The lifetime is the sender's to ask for and the receiver's to cap: zero is refused, a
/// shorter one is honoured, a longer one is cut (an interrupt to its minute), a changed one
/// breaks the signature, and a frame presented again later is a replay however long its
/// item could still live.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_lifetime_is_capped_by_the_receiver_tamper_evident_and_never_replayable() {
    tokio::time::timeout(BOUND, async {
        let (clock, mut srv_spec) = receiver_on_a_hand_clock("allow");
        srv_spec.can_interrupt = true;
        let (hq, srv) = rig(Spec::new(1, "srv", 2), srv_spec).await;
        let start = clock.load(Ordering::SeqCst);
        let frame = |seq: u64, prev: Vec<u8>, id: &'static str, mode: &'static str, life: u64| {
            content_frame(&hq, &srv, seq, prev, id, mode, serde_json::json!(life))
        };

        // No lifetime at all is refused before any effect.
        let none = frame(1, Vec::new(), "m-zero", "Steer", 0).await;
        assert!(matches!(
            present(&hq, none).await.outcome,
            FrameOutcome::Refused(FrameRefusal::Malformed)
        ));
        assert_eq!(item_left_ms(&srv, &hq, "m-zero", start), None);

        // A changed lifetime is a different message: the signature no longer holds.
        let short = frame(1, Vec::new(), "m-short", "Steer", 90_000).await;
        let mut tampered = short.clone();
        tampered.body["lifetime_ms"] = serde_json::json!(ITEM_LIFETIME_MS);
        assert!(!present(&hq, tampered).await.outcome.is_accepted());
        assert_eq!(item_left_ms(&srv, &hq, "m-short", start), None);

        // The untampered frame is taken, and a shorter lifetime than the cap is honoured.
        let hash = entry_hash(&short.header).expect("hash");
        assert!(present(&hq, short.clone()).await.outcome.is_accepted());
        let left = item_left_ms(&srv, &hq, "m-short", start).expect("queued");
        assert!((85_000..=90_000).contains(&left), "{left} ms");

        // Far above the cap: taken, and cut to it.
        let over = frame(2, hash, "m-over", "Steer", 10 * ITEM_LIFETIME_MS).await;
        let hash = entry_hash(&over.header).expect("hash");
        assert!(present(&hq, over).await.outcome.is_accepted());
        let left = item_left_ms(&srv, &hq, "m-over", start).expect("queued");
        assert!(
            (ITEM_LIFETIME_MS - 5_000..=ITEM_LIFETIME_MS).contains(&left),
            "{left} ms"
        );

        // An interrupt keeps its minute whatever it signed.
        let interrupt = frame(3, hash, "m-int", "Interrupt", ITEM_LIFETIME_MS).await;
        let hash = entry_hash(&interrupt.header).expect("hash");
        assert!(present(&hq, interrupt).await.outcome.is_accepted());
        let left = item_left_ms(&srv, &hq, "m-int", start).expect("queued");
        assert!(
            (INTERRUPT_LIFETIME_MS - 5_000..=INTERRUPT_LIFETIME_MS).contains(&left),
            "{left} ms"
        );

        // Two minutes on, the short one has lapsed and the capped one still waits.
        clock.store(start + 2 * FRAME_TTL_MS as u64, Ordering::SeqCst);
        assert_eq!(srv.receiver.retire_expired(), 2);
        let key = |id: &str| item_key(&hq, &MessageId::parse(id).unwrap());
        let receipt = |id: &str| {
            srv.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(&key(id)))
        };
        assert_eq!(
            receipt("m-short"),
            Some(DeliveryReceipt::Refused(RefusalReason::Expired))
        );
        assert_eq!(receipt("m-over"), Some(DeliveryReceipt::Queued));

        // The very first frame, presented again, is a replay; it takes no effect.
        let reply = present(&hq, short).await;
        assert!(matches!(
            reply.outcome,
            FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch)
        ));
        assert_eq!(
            receipt("m-short"),
            Some(DeliveryReceipt::Refused(RefusalReason::Expired)),
            "an expired item is not revived by its own frame"
        );

        // A frame whose own validity has run out is refused at the door, whatever life its
        // item was signed for, and it takes no feed position: the next frame is still at 4.
        let mut stale_body = content_frame(
            &hq,
            &srv,
            4,
            hash.clone(),
            "m-stale",
            "Steer",
            serde_json::json!(ITEM_LIFETIME_MS),
        )
        .await
        .body;
        stale_body["message"] = serde_json::json!("m-stale");
        let stale = signed_until(1, 4, hash.clone(), stale_body, wall_ms() - 1);
        assert!(!present(&hq, stale).await.outcome.is_accepted());
        assert_eq!(item_left_ms(&srv, &hq, "m-stale", start), None);

        // A fresh frame for an id whose item has lapsed is the same message while the
        // id is fenced: it queues nothing and revives nothing.
        let fenced = frame(4, hash, "m-short", "Steer", 90_000).await;
        let hash = entry_hash(&fenced.header).expect("hash");
        let _ = present(&hq, fenced).await;
        assert_eq!(item_left_ms(&srv, &hq, "m-short", start), None);
        assert_eq!(
            receipt("m-short"),
            Some(DeliveryReceipt::Refused(RefusalReason::Expired))
        );

        // And for an id still waiting it is answered from what the mailbox holds.
        let again = frame(5, hash, "m-over", "Steer", ITEM_LIFETIME_MS).await;
        let left_before = item_left_ms(&srv, &hq, "m-over", start);
        assert!(present(&hq, again).await.outcome.is_accepted());
        assert_eq!(item_left_ms(&srv, &hq, "m-over", start), left_before);
        assert_eq!(receipt("m-over"), Some(DeliveryReceipt::Queued));
    })
    .await
    .expect("bounded");
}

/// A submission signed for less than its frame stays valid for, that runs out while the
/// receiver waits on a consent card, is refused as expired. That refusal is definitive, so the
/// submission is spent: presenting the same signed frame again, still inside its frame
/// validity, is a replay and neither opens a card nor queues anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submission_refused_as_expired_during_consent_cannot_be_taken_by_presenting_it_again() {
    tokio::time::timeout(BOUND, async {
        let (clock, mut slow) = receiver_on_a_hand_clock("allow");
        slow.consent = Consent::gated(VerifiedPeerConsent::Accept);
        let consent = slow.consent.clone();
        let (hq, srv) = rig(Spec::new(1, "srv", 2), slow).await;
        let frame = content_frame(
            &hq,
            &srv,
            1,
            Vec::new(),
            "m-spent",
            "Steer",
            serde_json::json!(60_000),
        )
        .await;

        let presenting = present(&hq, frame.clone());
        let answering = async {
            // Structural: the card must open (the test fails if it never does), and only
            // then does the receiver's clock pass the item's horizon, with the card open.
            tokio::time::timeout(Duration::from_secs(10), async {
                while consent.calls() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the consent card opened");
            clock.fetch_add(60_001, Ordering::SeqCst);
            consent.answer_card();
        };
        let (reply, ()) = tokio::join!(presenting, answering);
        assert!(matches!(
            reply.outcome,
            FrameOutcome::Refused(FrameRefusal::Declined)
        ));
        assert_eq!(
            proof_from_verdict(
                reply.outcome,
                reply.answer.as_deref(),
                LastConfirmed::Nothing
            ),
            DeliveryReceipt::Refused(RefusalReason::Expired)
        );
        let cards = consent.calls();

        let again = present(&hq, frame).await;
        assert!(
            matches!(
                again.outcome,
                FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch)
            ),
            "{again:?}"
        );
        assert_eq!(consent.calls(), cards, "no second card");
        assert_eq!(
            item_left_ms(&srv, &hq, "m-spent", 0),
            None,
            "nothing queued"
        );
    })
    .await
    .expect("bounded");
}

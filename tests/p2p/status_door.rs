#![cfg(feature = "p2p")]
//! Story 26.5 U2: who may send this host a roster-status frame, and what the ingress does with
//! one before the door sees it.
//!
//! The door is a recorder: the status host behind it has its own tests. What is proved here is
//! the ingress's order (envelope, signer, replay window, strict decode, destination, switch,
//! door) and that every frame is answered with a short token or refused as a kind this build
//! does not carry. Every frame travels the production `run` path over the ingress seam.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustain::adapters::iroh::IrohPeerIngress;
use rustain::adapters::rap::{
    AgentSigner, StatusDoor, StatusEnd, StatusFrame, StatusOp, StatusRefusal, StatusReply,
    StatusSession, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler, entry_hash,
    seal_status,
};
use rustain::domain::models::{
    AgentEnvelope, AgentId, AgentMessage, CorrelationId, FeedPosition, FrameOutcome, FrameRefusal,
    FrameReply, MessageKind, PeerId,
};
use rustain::domain::ports::{
    AgentMessageBus, FrameResponder, InboundFrame, PeerDeliveryRecord, PeerInteractionRecorder,
    RelationshipDeliveryPolicy, TransportRefusalRecord,
};
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const NOW_MS: i64 = 1_000;
const WAIT: Duration = Duration::from_secs(20);

/// Paired with the host.
const HQ: u8 = 3;
/// Paired too, and the other end of a frame signed by someone else.
const OTHER: u8 = 5;
/// Not paired.
const STRANGER: u8 = 4;

fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn signer(seed: u8) -> AgentSigner {
    AgentSigner::from_signing_key(signing_key(seed))
}

fn peer_of(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

fn write_allowlist(workspace: &Path, seeds: &[u8]) {
    let rustain = workspace.join(".rustain");
    std::fs::create_dir_all(&rustain).expect("create config dir");
    let entries = seeds
        .iter()
        .map(|seed| {
            let x = URL_SAFE_NO_PAD.encode(signing_key(*seed).verifying_key().to_bytes());
            format!(r#""client-{seed}":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}"#)
        })
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        rustain.join("p2p.json"),
        format!(r#"{{"listen":true,"agents":{{{entries}}}}}"#),
    )
    .expect("write allowlist");
}

struct RecordingConsumer;

#[async_trait]
impl VerifiedPeerConsumer for RecordingConsumer {
    async fn consent(
        &self,
        _: &AgentId,
        _: &AgentMessage,
        _: &PeerId,
    ) -> Result<VerifiedPeerConsent, String> {
        Ok(VerifiedPeerConsent::Accept)
    }

    async fn ingest(&self, _: &AgentId, _: AgentMessage, _: &PeerId) -> Result<(), String> {
        Ok(())
    }
}

struct NullRecorder;

#[async_trait]
impl PeerInteractionRecorder for NullRecorder {
    async fn record_peer_delivery(&self, _: PeerDeliveryRecord) -> Result<(), String> {
        Ok(())
    }

    async fn record_transport_refusal(&self, _: TransportRefusalRecord) -> Result<(), String> {
        Ok(())
    }
}

/// A door that remembers what it was asked and answers as the test says.
struct StatusRecorder {
    on: AtomicBool,
    reply: parking_lot::Mutex<StatusReply>,
    handled: mpsc::UnboundedSender<(PeerId, StatusFrame)>,
}

#[async_trait]
impl StatusDoor for StatusRecorder {
    async fn enabled(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    async fn handle(&self, from: &PeerId, frame: StatusFrame) -> StatusReply {
        let _ = self.handled.send((from.clone(), frame));
        *self.reply.lock()
    }
}

struct Seam {
    frames: mpsc::Sender<InboundFrame>,
    door: Arc<StatusRecorder>,
    handled: mpsc::UnboundedReceiver<(PeerId, StatusFrame)>,
    local: PeerId,
    shutdown: CancellationToken,
    _domain: mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
    _tmp: tempfile::TempDir,
}

fn seam(bind_door: bool) -> Seam {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist(tmp.path(), &[HQ, OTHER]);
    let (domain_tx, domain) = mpsc::unbounded_channel();
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    let handler = Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        Arc::new(ArcSwap::from_pointee(bus)),
        domain_tx,
        Arc::new(RecordingConsumer),
        Arc::new(NullRecorder),
    ));
    let (frames, inbound) = mpsc::channel(16);
    let ingress = Arc::new(IrohPeerIngress::with_inbound(
        inbound,
        handler,
        tmp.path().to_path_buf(),
        || NOW_MS,
    ));
    let local = peer_of(17);
    let (handled_tx, handled) = mpsc::unbounded_channel();
    let door = Arc::new(StatusRecorder {
        on: AtomicBool::new(true),
        reply: parking_lot::Mutex::new(StatusReply::Accepted),
        handled: handled_tx,
    });
    if bind_door {
        assert!(ingress.bind_status(local.clone(), door.clone() as Arc<dyn StatusDoor>));
        assert!(
            !ingress.bind_status(local.clone(), door.clone() as Arc<dyn StatusDoor>),
            "a door is bound once"
        );
    }
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Seam {
        frames,
        door,
        handled,
        local,
        shutdown,
        _domain: domain,
        _tmp: tmp,
    }
}

async fn in_time<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future)
        .await
        .expect("the test finishes in bounded time")
}

fn after(envelope: &AgentEnvelope<serde_json::Value>) -> FeedPosition {
    FeedPosition {
        next_sequence: envelope.header.sequence + 1,
        prev_hash: entry_hash(&envelope.header).expect("header hash"),
    }
}

fn end(to: &PeerId) -> StatusFrame {
    StatusFrame {
        to: to.clone(),
        op: StatusOp::End(StatusEnd {
            session: StatusSession::parse("srv-1").unwrap(),
            epoch: 1,
        }),
    }
}

/// A status envelope whose body text is the caller's, signed as a real sender would.
fn with_text(
    from: &AgentSigner,
    text: &str,
    position: &FeedPosition,
) -> AgentEnvelope<serde_json::Value> {
    let local = from.identity().peer_id.as_str().to_owned();
    from.sign(
        AgentId::from_peer_path(&format!("{local}/roster-status")).expect("sender"),
        AgentId::from_peer_path(&format!("{local}/roster-status-peer")).expect("recipient"),
        CorrelationId::new(format!("status-test-{}", position.next_sequence)),
        MessageKind::Status,
        String::new(),
        position.next_sequence,
        NOW_MS + 60_000,
        format!("nonce-{}", position.next_sequence),
        position.prev_hash.clone(),
        serde_json::Value::String(text.to_owned()),
    )
    .expect("sign envelope")
}

impl Seam {
    async fn deliver(
        &self,
        envelope: AgentEnvelope<serde_json::Value>,
        endpoint: &AgentSigner,
    ) -> FrameReply {
        let (responder, verdict) = FrameResponder::channel();
        self.frames
            .send(InboundFrame {
                envelope,
                peer_id: endpoint.identity().peer_id.clone(),
                responder: Some(responder),
            })
            .await
            .expect("the ingress is listening");
        in_time(verdict).await.expect("answered")
    }

    /// Whether the ingress answered at all: a sender it owes no word to hears nothing, and its
    /// responder is dropped.
    async fn answered(
        &self,
        envelope: AgentEnvelope<serde_json::Value>,
        endpoint: &AgentSigner,
    ) -> bool {
        let (responder, verdict) = FrameResponder::channel();
        self.frames
            .send(InboundFrame {
                envelope,
                peer_id: endpoint.identity().peer_id.clone(),
                responder: Some(responder),
            })
            .await
            .expect("the ingress is listening");
        in_time(verdict).await.is_ok()
    }

    fn untouched(&mut self) {
        assert!(self.handled.try_recv().is_err(), "the door was never asked");
    }
}

fn token(reply: &FrameReply) -> Option<String> {
    reply.answer.clone()
}

#[tokio::test]
async fn a_paired_hosts_frame_reaches_the_door_and_the_door_answers_it() {
    in_time(async {
        let mut seam = seam(true);
        let hq = signer(HQ);
        let first = seal_status(&hq, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        let reply = seam.deliver(first.clone(), &hq).await;
        assert_eq!(reply.outcome, FrameOutcome::Accepted);
        assert_eq!(token(&reply).as_deref(), Some("ok"));
        let (from, frame) = seam.handled.recv().await.expect("the door ran");
        assert_eq!(
            from,
            peer_of(HQ),
            "the verified signer, not a claim of the frame"
        );
        assert_eq!(frame, end(&seam.local));

        // A refusal is the door's answer, and the frame's position is spent all the same: the
        // sender's next frame chains after it.
        *seam.door.reply.lock() = StatusReply::Refused(StatusRefusal::Stale);
        let second = seal_status(&hq, &end(&seam.local), &after(&first), NOW_MS).unwrap();
        let reply = seam.deliver(second, &hq).await;
        assert_eq!(token(&reply).as_deref(), Some("refused:stale"));
        assert!(seam.handled.recv().await.is_some());
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn a_frame_the_ingress_cannot_vouch_for_never_reaches_the_door() {
    in_time(async {
        let mut seam = seam(true);
        let hq = signer(HQ);
        let mut position = FeedPosition::start();
        let valid = serde_json::to_string(&serde_json::json!({
            "op": {"end": {"session": "srv-1", "epoch": 1}}, "to": seam.local.as_str(), "v": 1
        }))
        .unwrap();
        let local = seam.local.clone();
        let others = peer_of(18);
        type Build<'a> = Box<dyn Fn(&FeedPosition) -> AgentEnvelope<serde_json::Value> + 'a>;
        let cases: Vec<(&str, Build<'_>, &str)> = vec![
            (
                "another destination",
                Box::new(|at| seal_status(&hq, &end(&others), at, NOW_MS).unwrap()),
                "refused:malformed",
            ),
            (
                "an unreadable body",
                Box::new(|at| with_text(&hq, "not json", at)),
                "refused:malformed",
            ),
            (
                "a version this build lacks",
                Box::new(|at| {
                    let text = format!(r#"{{"op":{{}},"to":"{}","v":2}}"#, local.as_str());
                    with_text(&hq, &text, at)
                }),
                "refused:unsupported",
            ),
            (
                "a repeated field",
                Box::new(|at| with_text(&hq, &valid.replacen("\"v\":1", "\"v\":1,\"v\":1", 1), at)),
                "refused:malformed",
            ),
            (
                "a field the family does not have",
                Box::new(|at| {
                    with_text(
                        &hq,
                        &valid.replacen("\"epoch\":1", "\"epoch\":1,\"prompt\":\"x\"", 1),
                        at,
                    )
                }),
                "refused:malformed",
            ),
        ];
        for (what, build, expected) in cases {
            let envelope = build(&position);
            let reply = seam.deliver(envelope.clone(), &hq).await;
            assert_eq!(token(&reply).as_deref(), Some(expected), "{what}");
            // The position was spent: the next case chains after it.
            position = after(&envelope);
        }
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn a_replayed_frame_is_refused_before_the_door() {
    in_time(async {
        let mut seam = seam(true);
        let hq = signer(HQ);
        let envelope = seal_status(&hq, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        let first = seam.deliver(envelope.clone(), &hq).await;
        assert_eq!(first.outcome, FrameOutcome::Accepted);
        assert!(seam.handled.recv().await.is_some());

        let replay = seam.deliver(envelope, &hq).await;
        assert!(
            matches!(replay.outcome, FrameOutcome::Refused(_)),
            "{:?}",
            replay.outcome
        );
        assert_eq!(token(&replay), None);
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn a_frame_signed_by_one_host_on_another_hosts_connection_is_refused() {
    in_time(async {
        let mut seam = seam(true);
        // Both are paired; the envelope names HQ as signer but arrives on OTHER's endpoint.
        let envelope = seal_status(
            &signer(HQ),
            &end(&seam.local),
            &FeedPosition::start(),
            NOW_MS,
        )
        .unwrap();
        let reply = seam.deliver(envelope, &signer(OTHER)).await;
        assert!(
            matches!(reply.outcome, FrameOutcome::Refused(_)),
            "{:?}",
            reply.outcome
        );
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn a_host_that_is_not_paired_gets_the_allowlist_refusal_and_no_token() {
    in_time(async {
        let mut seam = seam(true);
        let stranger = signer(STRANGER);
        let envelope =
            seal_status(&stranger, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        assert!(
            !seam.answered(envelope, &stranger).await,
            "an unpaired host is given no answer at all, so it learns nothing of status"
        );
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

/// Pairing is judged on every frame, not once at the slot: a host revoked while its
/// connection is open meets the allowlist refusal, not the door.
#[tokio::test]
async fn a_host_revoked_on_an_open_connection_never_reaches_the_door() {
    in_time(async {
        let mut seam = seam(true);
        let hq = signer(HQ);
        let first = seal_status(&hq, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        let next = after(&first);
        let reply = seam.deliver(first, &hq).await;
        assert_eq!(token(&reply).as_deref(), Some("ok"));
        assert!(
            seam.handled.try_recv().is_ok(),
            "the paired host reached the door"
        );

        write_allowlist(seam._tmp.path(), &[OTHER]);
        let second = seal_status(&hq, &end(&seam.local), &next, NOW_MS).unwrap();
        let reply = seam.deliver(second, &hq).await;
        assert_eq!(
            reply.outcome,
            FrameOutcome::Refused(FrameRefusal::NotAdmitted)
        );
        assert_eq!(token(&reply), None);
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn with_status_off_the_door_is_not_asked_and_the_paired_sender_is_told() {
    in_time(async {
        let mut seam = seam(true);
        seam.door.on.store(false, Ordering::SeqCst);
        let hq = signer(HQ);
        let envelope = seal_status(&hq, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        let reply = seam.deliver(envelope, &hq).await;
        assert_eq!(token(&reply).as_deref(), Some("refused:off"));
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

/// A host that has never heard of status (nothing bound) refuses the kind like any unknown
/// one, which leaves a build without it, an older peer's view, unaffected: it is the same
/// refusal an older build gives.
#[tokio::test]
async fn with_no_door_bound_a_status_frame_is_refused_like_any_kind_this_build_lacks() {
    in_time(async {
        let mut seam = seam(false);
        let hq = signer(HQ);
        let envelope = seal_status(&hq, &end(&seam.local), &FeedPosition::start(), NOW_MS).unwrap();
        let reply = seam.deliver(envelope, &hq).await;
        assert!(
            matches!(reply.outcome, FrameOutcome::Refused(_)),
            "{:?}",
            reply.outcome
        );
        assert_eq!(token(&reply), None);
        seam.untouched();
        seam.shutdown.cancel();
    })
    .await;
}

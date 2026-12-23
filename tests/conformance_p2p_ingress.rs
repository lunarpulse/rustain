#![cfg(feature = "p2p")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine as _;
use rustain::adapters::iroh::{IrohPeerIngress, IrohPeerTransport, PeerIngressError};
use rustain::adapters::peer_authority::listener_requested as p2p_listener_requested;
use rustain::adapters::rap::{
    AgentSigner, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler, entry_hash,
};
use rustain::domain::models::{
    AgentEnvelope, AgentId, AgentMessage, CorrelationId, Ed25519Sig, FrameOutcome, FrameRefusal,
    MessageKind, PeerId, RelayMode,
};
use rustain::domain::ports::{
    AgentMessageBus, PeerDeliveryRecord, PeerInteractionRecorder, PeerTransport,
    PeerTransportError, RelationshipDeliveryPolicy, TransportRefusalRecord,
};
use rustain::infrastructure::paths::workspace_p2p_config_path;
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::{Mutex, mpsc};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn source(relative: &str) -> String {
    std::fs::read_to_string(root().join(relative))
        .unwrap_or_else(|error| panic!("read {relative}: {error}"))
}

fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn write_allowlist(workspace: &Path, seed: Option<u8>) {
    write_allowlist_pins(workspace, seed.as_slice());
}

fn write_allowlist_pins(workspace: &Path, seeds: &[u8]) {
    let rustain = workspace.join(".rustain");
    std::fs::create_dir_all(&rustain).expect("create config dir");
    let entries = seeds
        .iter()
        .map(|seed| {
            let x = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(signing_key(*seed).verifying_key().to_bytes());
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

fn signed_envelope(
    signer: &AgentSigner,
    sequence: u64,
    prev_hash: Vec<u8>,
    correlation: &str,
    body: &str,
) -> AgentEnvelope<serde_json::Value> {
    signed_envelope_to(
        signer,
        "local-recipient",
        sequence,
        prev_hash,
        correlation,
        body,
    )
}

/// Address a specific local recipient. Two peers writing to the SAME recipient
/// are serialised by that recipient's own mailbox, so a test about transport
/// isolation has to give them separate recipients or it measures the wrong seam.
fn signed_envelope_to(
    signer: &AgentSigner,
    recipient: &str,
    sequence: u64,
    prev_hash: Vec<u8>,
    correlation: &str,
    body: &str,
) -> AgentEnvelope<serde_json::Value> {
    let sender = AgentId::from_peer_path(&format!(
        "{}/peer-transport",
        signer.identity().peer_id.as_str()
    ))
    .expect("peer-rooted sender");
    // ⚑ Rooted at the signer's own namespace — the recipient rule 18.4a
    // enforces (`DF-18-4d-RECIPIENT-NAMESPACE`). Pre-18.4a this helper took a
    // bare recipient string, which the delivery front door now refuses.
    let recipient = if recipient.contains('/') {
        recipient.to_owned()
    } else {
        format!("{}/{recipient}", signer.identity().peer_id.as_str())
    };
    signer
        .sign(
            sender,
            AgentId::parse(&recipient).expect("recipient"),
            CorrelationId::new(correlation),
            MessageKind::PeerMessage,
            String::new(),
            sequence,
            2_000,
            format!("nonce-{sequence}"),
            prev_hash,
            serde_json::json!(body),
        )
        .expect("sign envelope")
}

impl Default for RecordingConsumer {
    fn default() -> Self {
        Self {
            bodies: Mutex::new(Vec::new()),
            failures_remaining: AtomicUsize::new(0),
            taken: AtomicUsize::new(0),
            stalled_peer: Mutex::new(None),
            gate: tokio::sync::Semaphore::new(0),
        }
    }
}

struct RecordingConsumer {
    bodies: Mutex<Vec<String>>,
    failures_remaining: AtomicUsize,
    taken: AtomicUsize,
    /// Frames from this peer stall inside `ingest` until `release` is called —
    /// the shape of a recipient that has taken a message and not finished.
    stalled_peer: Mutex<Option<PeerId>>,
    gate: tokio::sync::Semaphore,
}

impl RecordingConsumer {
    fn fail_next(&self) {
        self.failures_remaining.store(1, Ordering::SeqCst);
    }

    async fn stall(&self, peer: &PeerId) {
        *self.stalled_peer.lock().await = Some(peer.clone());
    }

    /// Let the stalled recipient finish and stop stalling its later frames.
    async fn release(&self) {
        *self.stalled_peer.lock().await = None;
        self.gate.add_permits(1);
    }

    /// Messages the recipient has taken, whether or not it finished with them.
    fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    async fn bodies(&self) -> Vec<String> {
        self.bodies.lock().await.clone()
    }
}

#[async_trait]
impl VerifiedPeerConsumer for RecordingConsumer {
    async fn consent(
        &self,
        _recipient: &AgentId,
        _content: &AgentMessage,
        _peer_id: &PeerId,
    ) -> Result<VerifiedPeerConsent, String> {
        Ok(VerifiedPeerConsent::Accept)
    }

    async fn ingest(
        &self,
        _recipient: &AgentId,
        content: AgentMessage,
        peer_id: &PeerId,
    ) -> Result<(), String> {
        self.taken.fetch_add(1, Ordering::SeqCst);
        if self
            .failures_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err("injected downstream refusal".to_owned());
        }
        let stalled = self.stalled_peer.lock().await.clone();
        if stalled.as_ref() == Some(peer_id) {
            self.gate.acquire().await.expect("gate stays open").forget();
        }
        self.bodies.lock().await.push(content.content);
        Ok(())
    }
}

#[derive(Default)]
struct RecordingRecorder {
    deliveries: Mutex<Vec<PeerDeliveryRecord>>,
    refusals: Mutex<Vec<TransportRefusalRecord>>,
}

#[async_trait]
impl PeerInteractionRecorder for RecordingRecorder {
    async fn record_peer_delivery(&self, record: PeerDeliveryRecord) -> Result<(), String> {
        self.deliveries.lock().await.push(record);
        Ok(())
    }

    async fn record_transport_refusal(&self, record: TransportRefusalRecord) -> Result<(), String> {
        self.refusals.lock().await.push(record);
        Ok(())
    }
}

fn front_door_fixture() -> (
    Arc<VerifiedPeerFrameHandler>,
    Arc<RecordingConsumer>,
    mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
) {
    let (domain_tx, domain_rx) = mpsc::unbounded_channel();
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    let bus_slot = Arc::new(ArcSwap::from_pointee(bus));
    let consumer = Arc::new(RecordingConsumer::default());
    let handler = Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        bus_slot,
        domain_tx,
        consumer.clone(),
        Arc::new(RecordingRecorder::default()),
    ));
    (handler, consumer, domain_rx)
}

async fn endpoint_fixture(
    workspace: &Path,
) -> (
    Arc<IrohPeerTransport>,
    Arc<IrohPeerTransport>,
    IrohPeerIngress,
    Arc<RecordingConsumer>,
    mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
    PeerId,
) {
    write_allowlist(workspace, Some(23));
    let server = Arc::new(
        IrohPeerTransport::bind(
            signing_key(17).to_bytes(),
            HashMap::new(),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind server"),
    );
    let server_identity = rustain::adapters::iroh::derive_peer_endpoint_identity(
        &signing_key(17).verifying_key().to_bytes(),
    )
    .expect("server identity");
    let client = Arc::new(
        IrohPeerTransport::bind(
            signing_key(23).to_bytes(),
            HashMap::from([(
                server_identity.peer_id.clone(),
                server.local_address().expect("server address"),
            )]),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind client"),
    );
    client
        .dial(&server_identity.peer_id)
        .await
        .expect("dial server");
    let (handler, consumer, domain_rx) = front_door_fixture();
    let ingress =
        IrohPeerIngress::with_now(server.clone(), handler, workspace.to_path_buf(), || 1_000)
            .expect("compose ingress");
    (
        server,
        client,
        ingress,
        consumer,
        domain_rx,
        server_identity.peer_id,
    )
}

#[tokio::test]
async fn two_endpoint_keystone_verifies_before_reaching_the_front_door() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (server, client, ingress, consumer, _domain_rx, server_id) =
        endpoint_fixture(tmp.path()).await;
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let first = signed_envelope(&signer, 1, Vec::new(), "corr-1", "accepted");

    // ⚠ The send now waits for the receiver's verdict, so the two halves must run
    // concurrently. Sending first and accepting afterwards would sit on the
    // verdict timeout — and that shape is what made the old fire-and-forget
    // `send_to` unable to tell an operator anything.
    let (sent, accepted) = tokio::join!(
        client.send_to(&server_id, first.clone()),
        ingress.accept_next()
    );
    assert_eq!(accepted.expect("accept frame"), 1);
    assert_eq!(
        sent.expect("send valid frame").outcome(),
        FrameOutcome::Accepted,
        "the sender must learn the acceptance, not infer it from a successful write"
    );
    assert_eq!(consumer.bodies.lock().await.as_slice(), &["accepted"]);

    let mut tampered = signed_envelope(
        &signer,
        2,
        entry_hash(&first.header).expect("first hash"),
        "corr-2",
        "must not arrive",
    );
    let mut signature = tampered.signature.as_bytes().to_vec();
    signature[0] ^= 0x01;
    tampered.signature = Ed25519Sig(signature);
    let (sent, accepted) =
        tokio::join!(client.send_to(&server_id, tampered), ingress.accept_next());
    assert!(matches!(
        accepted,
        Err(PeerIngressError::Transport(
            PeerTransportError::SignatureInvalid(_)
        ))
    ));
    assert_eq!(
        sent.expect("transport carries untrusted frame").outcome(),
        FrameOutcome::Refused(FrameRefusal::SignatureInvalid),
        "the sender is told the class, never a claim that the frame landed"
    );
    assert_eq!(consumer.bodies.lock().await.as_slice(), &["accepted"]);

    client.shutdown().await.expect("shutdown client");
    server.shutdown().await.expect("shutdown server");
}

#[tokio::test]
async fn replay_position_commits_only_after_downstream_acceptance() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (server, client, ingress, consumer, _domain_rx, server_id) =
        endpoint_fixture(tmp.path()).await;
    consumer.fail_next();
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let envelope = signed_envelope(&signer, 1, Vec::new(), "retryable", "retry me");

    let (sent, accepted) = tokio::join!(
        client.send_to(&server_id, envelope.clone()),
        ingress.accept_next()
    );
    assert!(matches!(accepted, Err(PeerIngressError::Delivery(_))));
    assert_eq!(
        sent.expect("send first attempt").outcome(),
        FrameOutcome::Refused(FrameRefusal::Unavailable),
        "a downstream failure is a refusal the sender is told about, not silence"
    );
    let (sent, accepted) =
        tokio::join!(client.send_to(&server_id, envelope), ingress.accept_next());
    assert_eq!(accepted.expect("retry accepted"), 1);
    assert_eq!(
        sent.expect("retry same frame").outcome(),
        FrameOutcome::Accepted
    );
    assert_eq!(consumer.bodies.lock().await.as_slice(), &["retry me"]);

    client.shutdown().await.expect("shutdown client");
    server.shutdown().await.expect("shutdown server");
}

#[tokio::test]
async fn allowlist_removal_refuses_the_next_frame_on_the_same_open_connection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (server, client, ingress, consumer, _domain_rx, server_id) =
        endpoint_fixture(tmp.path()).await;
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let first = signed_envelope(&signer, 1, Vec::new(), "before-removal", "before");
    let (sent, accepted) = tokio::join!(
        client.send_to(&server_id, first.clone()),
        ingress.accept_next()
    );
    accepted.expect("accepted before removal");
    assert_eq!(
        sent.expect("send before removal").outcome(),
        FrameOutcome::Accepted
    );
    assert_eq!(client.active_connection_count().await, 1);

    write_allowlist(tmp.path(), None);
    let second = signed_envelope(
        &signer,
        2,
        entry_hash(&first.header).expect("first hash"),
        "after-removal",
        "after",
    );
    let (sent, accepted) = tokio::join!(
        client.send_to(&server_id, second.clone()),
        ingress.accept_next()
    );
    assert!(matches!(
        accepted,
        Err(PeerIngressError::Transport(
            PeerTransportError::AllowlistEmpty
        ))
    ));
    // AC5/AC6 — the revocation is observable **from the sender's chair**, on a
    // connection that never closed. That is the property the two-host capture
    // records, and before this story it was invisible to the sender.
    assert_eq!(
        sent.expect("same connection remains writable").outcome(),
        FrameOutcome::Refused(FrameRefusal::NotAdmitted)
    );
    assert_eq!(consumer.bodies.lock().await.as_slice(), &["before"]);
    assert_eq!(client.active_connection_count().await, 1);

    write_allowlist(tmp.path(), Some(23));
    let (sent, accepted) = tokio::join!(client.send_to(&server_id, second), ingress.accept_next());
    assert_eq!(accepted.expect("re-allowed"), 2);
    assert_eq!(
        sent.expect("retry after re-allow").outcome(),
        FrameOutcome::Accepted
    );
    assert_eq!(
        consumer.bodies.lock().await.as_slice(),
        &["before", "after"]
    );
    assert_eq!(client.active_connection_count().await, 1);

    client.shutdown().await.expect("shutdown client");
    server.shutdown().await.expect("shutdown server");
}

/// Story 26.2 RR-262-32: after both votes the peer is only *probe-only*. Its key is in
/// no pin set, so ordinary inbound admission refuses its frames (the very frame that
/// is accepted once matching evidence promoted the grant); a probe-only grant admits
/// nothing but a probe.
#[tokio::test]
async fn a_probe_only_pairing_grant_admits_no_frame_until_it_is_promoted() {
    use rustain::adapters::peer_authority::Pairings;
    use rustain::domain::services::pairing::{GrantState, Hex, Proof};

    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist_pins(tmp.path(), &[]);
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let peer = signer.identity().peer_id.clone();
    let journal = Pairings::for_workspace(tmp.path());
    let ceremony = Hex([1_u8; 16]);
    journal
        .begin_pending(
            ceremony,
            "client-23",
            Hex(signing_key(23).verifying_key().to_bytes()),
        )
        .expect("pending");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("the roster accepts the peer");
    assert!(
        journal.proving_peer(&peer),
        "control: the probe path knows it"
    );

    let frame = signed_envelope(&signer, 1, Vec::new(), "probe-only", "while probe-only");
    frames
        .send(inbound(frame.clone(), &peer))
        .await
        .expect("queue frame");
    assert!(
        matches!(
            ingress.accept_next().await,
            Err(PeerIngressError::Transport(_))
        ),
        "a probe-only grant admitted a frame"
    );
    assert!(consumer.bodies().await.is_empty(), "nothing was delivered");

    // Matching evidence promotes it; the same frame is then an ordinary pinned peer's.
    let promoted = journal
        .promote(&Proof {
            ceremony,
            peer: grant.remote.clone(),
            relay: String::new(),
            generation: grant.generation,
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
        })
        .expect("promote");
    assert_eq!(promoted, GrantState::Committed);
    frames
        .send(inbound(frame, &peer))
        .await
        .expect("queue frame");
    assert_eq!(ingress.accept_next().await.expect("admitted"), 1);
    assert_eq!(consumer.bodies().await.as_slice(), &["while probe-only"]);
}

/// Story 26.2 R5-262-01 at the receiver: a pairing is not authority until its committed
/// marker is recorded. The crash image is the one a restart between the route and the marker
/// leaves (the ledger still says `Committing`; the operator roster was never written): the
/// very frame the committed pairing delivers is refused, an operator's own pin beside it is
/// delivered throughout, and the recovery that records the marker restores the first.
#[tokio::test]
async fn a_pairing_without_its_committed_marker_delivers_no_frame_until_the_marker() {
    use rustain::adapters::peer_authority::Pairings;
    use rustain::domain::services::pairing::{GrantState, Hex, Proof};

    let tmp = tempfile::tempdir().expect("tempdir");
    // An operator-owned pin first (seed 41): nobody's ceremony claims it.
    write_allowlist_pins(tmp.path(), &[41]);
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let paired = AgentSigner::from_signing_key(signing_key(23));
    let own = AgentSigner::from_signing_key(signing_key(41));
    let (paired_peer, own_peer) = (
        paired.identity().peer_id.clone(),
        own.identity().peer_id.clone(),
    );
    let journal = Pairings::for_workspace(tmp.path());
    let ceremony = Hex([1_u8; 16]);
    journal
        .begin_pending(
            ceremony,
            "client-23",
            Hex(signing_key(23).verifying_key().to_bytes()),
        )
        .expect("pending");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("roster accepts");
    assert_eq!(
        journal
            .promote(&Proof {
                ceremony,
                peer: grant.remote.clone(),
                relay: String::new(),
                generation: grant.generation,
                alias: grant.alias.clone(),
                route_rev: grant.route_new.clone(),
            })
            .expect("promote"),
        GrantState::Committed
    );
    // Control: the committed pairing's frame is delivered.
    let first = signed_envelope(&paired, 1, Vec::new(), "committed-1", "committed");
    frames
        .send(inbound(first.clone(), &paired_peer))
        .await
        .expect("queue");
    assert_eq!(ingress.accept_next().await.expect("admitted"), 1);

    // The crash image: the marker is not recorded.
    let ledger = tmp.path().join(".rustain/p2p-pairing.json");
    let text = std::fs::read_to_string(&ledger).expect("ledger");
    assert!(
        text.contains("\"Committed\""),
        "premise: the ledger's own spelling"
    );
    std::fs::write(&ledger, text.replace("\"Committed\"", "\"Committing\"")).expect("crash image");
    let second = signed_envelope(
        &paired,
        2,
        entry_hash(&first.header).expect("hash"),
        "committed-2",
        "after the crash",
    );
    frames
        .send(inbound(second.clone(), &paired_peer))
        .await
        .expect("queue");
    assert!(
        matches!(
            ingress.accept_next().await,
            Err(PeerIngressError::Transport(_))
        ),
        "a pairing with no committed marker admitted a frame"
    );
    assert_eq!(consumer.bodies().await.as_slice(), &["committed"]);
    // The operator's own pin is delivered throughout.
    frames
        .send(inbound(
            signed_envelope(&own, 1, Vec::new(), "own-1", "own"),
            &own_peer,
        ))
        .await
        .expect("queue");
    assert_eq!(ingress.accept_next().await.expect("own pin admitted"), 1);

    // The recovery records the marker: the same frame is then the pairing's.
    journal.recover().expect("recover");
    assert_eq!(
        journal
            .grant(&ceremony)
            .expect("read")
            .expect("grant")
            .state,
        GrantState::Committed
    );
    frames
        .send(inbound(second, &paired_peer))
        .await
        .expect("queue");
    assert_eq!(ingress.accept_next().await.expect("admitted again"), 2);
    assert_eq!(
        consumer.bodies().await.as_slice(),
        &["committed", "own", "after the crash"]
    );
}

/// The crash image of a revoke: its fence is durable (every grant it covers ended, the removal
/// owed) and the removal never ran.
fn owe_revoke(workspace: &Path, alias: &str) {
    let ledger = workspace.join(".rustain/p2p-pairing.json");
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger).expect("ledger")).expect("json");
    let generation = doc["generation"].as_u64().expect("generation") + 1;
    doc["generation"] = generation.into();
    let fence = serde_json::json!({"alias": alias, "peer": null, "generation": generation});
    doc["fences"]
        .as_array_mut()
        .expect("fences")
        .push(fence.clone());
    doc["revoking"]
        .as_array_mut()
        .expect("revoking")
        .push(fence);
    for grant in doc["grants"].as_object_mut().expect("grants").values_mut() {
        if grant["alias"] == alias {
            grant["state"] = "Cancelled".into();
        }
    }
    std::fs::write(&ledger, doc.to_string()).expect("write ledger");
}

/// Story 26.2 R8b at the receiver: a peer whose revoke is **owed** (the fence is durable and
/// the removal of its operator pin was interrupted) is refused on the very next frame, and
/// again by a restarted receiver before any recovery ran; the recovery that finishes the
/// removal keeps it refused. The operator's other pin is delivered throughout.
#[tokio::test]
async fn a_peer_whose_revoke_is_owed_is_refused_before_and_after_a_restart() {
    use rustain::adapters::peer_authority::Pairings;
    use rustain::domain::services::pairing::{GrantState, Hex, Proof};

    let tmp = tempfile::tempdir().expect("tempdir");
    // The operator pins both peers; the pairing is the same alias and key as one of them:
    // two independent owners, and one revoke removes both.
    write_allowlist_pins(tmp.path(), &[41, 23]);
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let paired = AgentSigner::from_signing_key(signing_key(23));
    let own = AgentSigner::from_signing_key(signing_key(41));
    let (paired_peer, own_peer) = (
        paired.identity().peer_id.clone(),
        own.identity().peer_id.clone(),
    );
    let journal = Pairings::for_workspace(tmp.path());
    let ceremony = Hex([1_u8; 16]);
    journal
        .begin_pending(
            ceremony,
            "client-23",
            Hex(signing_key(23).verifying_key().to_bytes()),
        )
        .expect("pending");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("the roster's identical pin is no conflict");
    assert_eq!(
        journal
            .promote(&Proof {
                ceremony,
                peer: grant.remote.clone(),
                relay: String::new(),
                generation: grant.generation,
                alias: grant.alias.clone(),
                route_rev: grant.route_new.clone(),
            })
            .expect("promote"),
        GrantState::Committed
    );
    let first = signed_envelope(&paired, 1, Vec::new(), "owed-1", "before the revoke");
    frames
        .send(inbound(first.clone(), &paired_peer))
        .await
        .expect("queue");
    assert_eq!(
        ingress.accept_next().await.expect("control: admitted"),
        1,
        "control"
    );

    // The revoke's fence is durable; the removal never ran (the interruption).
    owe_revoke(tmp.path(), "client-23");
    assert!(
        std::fs::read_to_string(workspace_p2p_config_path(tmp.path()))
            .expect("roster")
            .contains("client-23"),
        "premise: the operator pin is still on the roster"
    );
    let refused = |text: &'static str, sequence: u64, prev: Vec<u8>| {
        signed_envelope(&paired, sequence, prev, text, text)
    };
    let second = refused("while owed", 2, entry_hash(&first.header).expect("hash"));
    frames
        .send(inbound(second, &paired_peer))
        .await
        .expect("queue");
    assert!(
        matches!(
            ingress.accept_next().await,
            Err(PeerIngressError::Transport(_))
        ),
        "a peer whose revoke is owed was admitted"
    );
    frames
        .send(inbound(
            signed_envelope(&own, 1, Vec::new(), "own-1", "own"),
            &own_peer,
        ))
        .await
        .expect("queue");
    assert_eq!(ingress.accept_next().await.expect("own pin admitted"), 1);

    // A restarted receiver (nothing remembered), before any recovery ran.
    drop(ingress);
    drop(frames);
    let restarted = Pairings::for_workspace(tmp.path());
    let (ingress, frames, consumer_after, _domain_rx) = hermetic_ingress(tmp.path());
    frames
        .send(inbound(
            refused("after restart", 1, Vec::new()),
            &paired_peer,
        ))
        .await
        .expect("queue");
    assert!(
        matches!(
            ingress.accept_next().await,
            Err(PeerIngressError::Transport(_))
        ),
        "a restarted receiver admitted a peer whose revoke is owed"
    );
    // The recovery finishes the removal; the pin is gone and it stays refused.
    restarted.recover().expect("recover");
    assert!(
        !std::fs::read_to_string(workspace_p2p_config_path(tmp.path()))
            .expect("roster")
            .contains("client-23"),
        "the owed removal ran"
    );
    frames
        .send(inbound(
            refused("after recovery", 2, Vec::new()),
            &paired_peer,
        ))
        .await
        .expect("queue");
    assert!(matches!(
        ingress.accept_next().await,
        Err(PeerIngressError::Transport(_))
    ));
    assert_eq!(
        consumer.bodies().await.as_slice(),
        &["before the revoke", "own"]
    );
    assert!(consumer_after.bodies().await.is_empty());
}

/// The control: the operator's own pin of the **same key** is an independent owner of the
/// peer. Ending a pairing ceremony for it (an aborted re-pair, a replacement) never refuses
/// its frames or removes the pin; only `peer revoke`, which removes both owners, does.
#[tokio::test]
async fn an_independent_same_key_pin_keeps_delivering_until_the_revoke_removes_both_owners() {
    use rustain::adapters::peer_authority::Pairings;
    use rustain::domain::services::pairing::{GrantState, Hex, Proof};

    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist_pins(tmp.path(), &[23]);
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let peer = signer.identity().peer_id.clone();
    let journal = Pairings::for_workspace(tmp.path());
    let ceremony = Hex([1_u8; 16]);
    journal
        .begin_pending(
            ceremony,
            "client-23",
            Hex(signing_key(23).verifying_key().to_bytes()),
        )
        .expect("pending");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("roster accepts");
    assert_eq!(
        journal
            .promote(&Proof {
                ceremony,
                peer: grant.remote.clone(),
                relay: String::new(),
                generation: grant.generation,
                alias: grant.alias.clone(),
                route_rev: grant.route_new.clone(),
            })
            .expect("promote"),
        GrantState::Committed
    );
    let mut previous = Vec::new();
    for (sequence, body) in [(1_u64, "paired"), (2, "re-pair aborted"), (3, "settled")] {
        if sequence == 2 {
            // A second ceremony for the same peer begins and is abandoned.
            let again = Hex([2_u8; 16]);
            journal
                .begin_pending(
                    again,
                    "client-23",
                    Hex(signing_key(23).verifying_key().to_bytes()),
                )
                .expect("pending");
            journal.cancel(&again).expect("cancel");
        }
        if sequence == 3 {
            journal.recover().expect("recover");
        }
        let frame = signed_envelope(&signer, sequence, previous.clone(), body, body);
        previous = entry_hash(&frame.header).expect("hash");
        frames.send(inbound(frame, &peer)).await.expect("queue");
        assert_eq!(
            ingress
                .accept_next()
                .await
                .unwrap_or_else(|error| panic!("{body}: the independent pin was refused: {error}")),
            sequence
        );
    }
    assert!(
        std::fs::read_to_string(workspace_p2p_config_path(tmp.path()))
            .expect("roster")
            .contains("client-23"),
        "the operator's pin was removed by a pairing's end"
    );
    // The revoke removes both owners: the next frame is refused.
    journal.revoke("client-23").expect("revoke");
    let frame = signed_envelope(&signer, 4, previous, "after the revoke", "after the revoke");
    frames.send(inbound(frame, &peer)).await.expect("queue");
    assert!(matches!(
        ingress.accept_next().await,
        Err(PeerIngressError::Transport(_))
    ));
    assert_eq!(
        consumer.bodies().await.as_slice(),
        &["paired", "re-pair aborted", "settled"]
    );
}

#[test]
fn p2p_listen_config_requests_listener() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist(tmp.path(), Some(23));
    assert!(
        p2p_listener_requested(&workspace_p2p_config_path(tmp.path())).expect("read listener key")
    );
}

#[test]
fn keystone_and_production_ingress_forbid_all_three_front_door_bypasses() {
    let test_source = source("tests/conformance_p2p_ingress.rs");
    let agent_delivery = concat!("Agent", "Delivery {");
    let direct_deliver = concat!(".", "deliver(");
    let direct_handler = concat!(".", "handle_verified_peer_frame(");
    assert!(!test_source.contains(agent_delivery));
    assert!(!test_source.contains(direct_deliver));
    assert!(!test_source.contains(direct_handler));

    let ingress = source("src/adapters/iroh/ingress.rs");
    assert!(!ingress.contains(agent_delivery));
    assert!(!ingress.contains(concat!("Local", "MessageBus")));
    let process = ingress
        .split("async fn process_frame")
        .nth(1)
        .expect("production frame processor");
    let verify = process
        .find("verify_envelope_reserved")
        .expect("shared verifier call");
    let front_door = process
        .find("handle_verified_peer_frame")
        .expect("existing front-door call");
    assert!(
        verify < front_door,
        "front door must follow shared verification"
    );
}

fn hermetic_ingress(
    workspace: &Path,
) -> (
    Arc<IrohPeerIngress>,
    mpsc::Sender<rustain::domain::ports::InboundFrame>,
    Arc<RecordingConsumer>,
    mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
) {
    let (handler, consumer, domain_rx) = front_door_fixture();
    let (frames_tx, frames_rx) = mpsc::channel(16);
    let ingress = Arc::new(IrohPeerIngress::with_inbound(
        frames_rx,
        handler,
        workspace.to_path_buf(),
        || 1_000,
    ));
    (ingress, frames_tx, consumer, domain_rx)
}

fn inbound(
    envelope: AgentEnvelope<serde_json::Value>,
    peer_id: &PeerId,
) -> rustain::domain::ports::InboundFrame {
    rustain::domain::ports::InboundFrame {
        envelope,
        peer_id: peer_id.clone(),
        // A hermetic frame carries no answer channel. That is not a bypass: the
        // sender then reports an unknown outcome, which is exactly what a real
        // sender does when no verdict comes back.
        responder: None,
    }
}

/// Let every task that became runnable make progress. Under `start_paused` the
/// sleeps are instant, so this settles the runtime without a wall-clock race.
async fn settle_runtime() {
    for _ in 0..64 {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// AC2/m4, review decision D2. An ingest outcome that says nothing about
/// whether the recipient took the message must not be guessed at: the frame is
/// neither committed (which would lose it) nor released (which would let the
/// same signed frame be delivered twice).
#[tokio::test(start_paused = true)]
async fn an_uncertain_ingest_parks_the_reservation_until_the_worker_settles() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist(tmp.path(), Some(23));
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let peer = signer.identity().peer_id.clone();
    consumer.stall(&peer).await;

    let first = signed_envelope(&signer, 1, Vec::new(), "parked", "taken then stalled");
    let chained = signed_envelope(
        &signer,
        2,
        entry_hash(&first.header).expect("first hash"),
        "after-settlement",
        "after settlement",
    );
    for frame in [first.clone(), first.clone(), chained] {
        frames
            .send(inbound(frame, &peer))
            .await
            .expect("queue frame");
    }

    // The recipient takes the message and stalls; our own wait expires without
    // learning the outcome.
    assert!(matches!(
        ingress.accept_next().await,
        Err(PeerIngressError::Delivery(
            rustain::adapters::rap::PeerDeliveryError::IngestTimeout
        ))
    ));
    assert_eq!(consumer.taken(), 1);

    // The identical signed frame is refused while the outcome is unknown — a
    // rollback here is what would hand a peer a duplicate delivery.
    match ingress.accept_next().await {
        Err(PeerIngressError::Transport(PeerTransportError::ReplayRejected(reason))) => {
            assert!(
                reason.contains("pending"),
                "the refusal must name the parked reservation, got {reason}"
            );
        }
        other => panic!("expected a parked-reservation refusal, got {other:?}"),
    }
    assert_eq!(consumer.taken(), 1, "no second delivery of the same frame");

    // Once the recipient finishes, the worker's own outcome resolves the parked
    // reservation: the position commits, so the next frame in the chain fits.
    consumer.release().await;
    settle_runtime().await;
    assert_eq!(ingress.accept_next().await.expect("chained frame"), 2);
    assert_eq!(
        consumer.bodies().await.as_slice(),
        &["taken then stalled", "after settlement"]
    );
}

/// Review decision D3. Admission is per peer, so progress must be too: one
/// stalled recipient may not suspend every other peer's frames.
#[tokio::test(start_paused = true)]
async fn a_stalled_peer_does_not_block_another_peers_frame() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist_pins(tmp.path(), &[23, 29]);
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let stalled_signer = AgentSigner::from_signing_key(signing_key(23));
    let live_signer = AgentSigner::from_signing_key(signing_key(29));
    let stalled_peer = stalled_signer.identity().peer_id.clone();
    let live_peer = live_signer.identity().peer_id.clone();
    consumer.stall(&stalled_peer).await;

    let shutdown = tokio_util::sync::CancellationToken::new();
    let listener = tokio::spawn(Arc::clone(&ingress).run(shutdown.child_token()));

    frames
        .send(inbound(
            signed_envelope_to(
                &stalled_signer,
                "recipient-stalled",
                1,
                Vec::new(),
                "stalled",
                "stalled body",
            ),
            &stalled_peer,
        ))
        .await
        .expect("queue stalled frame");
    frames
        .send(inbound(
            signed_envelope_to(
                &live_signer,
                "recipient-live",
                1,
                Vec::new(),
                "live",
                "live body",
            ),
            &live_peer,
        ))
        .await
        .expect("queue live frame");

    settle_runtime().await;
    assert_eq!(
        consumer.bodies().await.as_slice(),
        &["live body"],
        "the unrelated peer's frame must land while the first recipient stalls"
    );

    consumer.release().await;
    settle_runtime().await;
    assert_eq!(consumer.bodies().await.len(), 2);

    shutdown.cancel();
    listener
        .await
        .expect("listener task")
        .expect("listener stops cleanly");
}

/// The other half of D3: concurrency across peers must not become reordering
/// within a peer. The feed is `prev_hash`-chained, so a swapped pair would be
/// refused as a fork rather than delivered out of order.
#[tokio::test(start_paused = true)]
async fn one_peers_frames_stay_in_arrival_order() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist(tmp.path(), Some(23));
    let (ingress, frames, consumer, _domain_rx) = hermetic_ingress(tmp.path());
    let signer = AgentSigner::from_signing_key(signing_key(23));
    let peer = signer.identity().peer_id.clone();

    let first = signed_envelope(&signer, 1, Vec::new(), "order-1", "first");
    let second = signed_envelope(
        &signer,
        2,
        entry_hash(&first.header).expect("first hash"),
        "order-2",
        "second",
    );

    let shutdown = tokio_util::sync::CancellationToken::new();
    let listener = tokio::spawn(Arc::clone(&ingress).run(shutdown.child_token()));
    for frame in [first, second] {
        frames
            .send(inbound(frame, &peer))
            .await
            .expect("queue frame");
    }

    settle_runtime().await;
    assert_eq!(consumer.bodies().await.as_slice(), &["first", "second"]);

    shutdown.cancel();
    listener
        .await
        .expect("listener task")
        .expect("listener stops cleanly");
}

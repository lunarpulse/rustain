#![cfg(feature = "p2p")]
//! Story 28.1, slice 4 unit B: who may send this host a room frame (AD-2803).
//!
//! The first group drives the real transport: a server with a room host over a data directory,
//! and clients that are paired, introduced into a room, or neither. The second group drives the
//! ingress seam with an injected clock, where a hundred endpoints are cheaper than a hundred
//! QUIC connections. Every frame in both groups travels the production `run` path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustain::adapters::iroh::{
    IrohPeerIngress, IrohPeerTransport, MAX_PEER_WORKERS, PAIRED_SLOT_RESERVE,
    ROOM_FRAMES_PER_SECOND, derive_peer_endpoint_identity,
};
use rustain::adapters::rap::{
    AgentSigner, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler, entry_hash,
};
use rustain::adapters::shared_room::wire::{
    LinkRefusal, ObjectBytes, Pull, RoomOp, RoomReply, RoomRequest, encode_link,
};
use rustain::adapters::shared_room::{
    Actor, Budget, Draft, EntryHash, GenesisBody, Hash32, InviteBody, JoinBody, Kind,
    MemberDescriptor, PermitScope, RemoveBody, RoomAuthority, RoomHost, RoomId, RoomOps,
    RoomPermit, RoomStore, UnsignedAcceptance, UnsignedEntry, VerifiedEntry, sign_acceptance,
    sign_entry, verify_entry,
};
use rustain::domain::clock::MockClock;
use rustain::domain::models::{
    AgentEnvelope, AgentId, AgentMessage, AppConfig, CorrelationId, FeedPosition, FrameOutcome,
    FrameRefusal, FrameVerdict, MessageKind, PeerId, RelayMode,
};
use rustain::domain::ports::{
    AgentMessageBus, InboundFrame, PeerDeliveryRecord, PeerInteractionRecorder, PeerTransport,
    RelationshipDeliveryPolicy, TransportRefusalRecord,
};
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const NOW_MS: i64 = 1_000;
const WAIT: Duration = Duration::from_secs(20);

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

// ── The front door the neighbouring files use ─────────────────────────────────────────────────

struct RecordingConsumer {
    delivered: mpsc::UnboundedSender<String>,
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
        _peer_id: &PeerId,
    ) -> Result<(), String> {
        self.delivered
            .send(content.content)
            .expect("receiver alive");
        Ok(())
    }
}

#[derive(Default)]
struct NullRecorder;

#[async_trait]
impl PeerInteractionRecorder for NullRecorder {
    async fn record_peer_delivery(&self, _record: PeerDeliveryRecord) -> Result<(), String> {
        Ok(())
    }

    async fn record_transport_refusal(
        &self,
        _record: TransportRefusalRecord,
    ) -> Result<(), String> {
        Ok(())
    }
}

fn front_door() -> (
    Arc<VerifiedPeerFrameHandler>,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
) {
    let (domain_tx, domain_rx) = mpsc::unbounded_channel();
    let (delivered, delivered_rx) = mpsc::unbounded_channel();
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    let handler = Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        Arc::new(ArcSwap::from_pointee(bus)),
        domain_tx,
        Arc::new(RecordingConsumer { delivered }),
        Arc::new(NullRecorder),
    ));
    (handler, delivered_rx, domain_rx)
}

/// A frame of an ordinary kind, rooted in the signer's own namespace.
fn ordinary(
    signer: &AgentSigner,
    kind: MessageKind,
    position: &FeedPosition,
    recipient: &str,
    body: &str,
) -> AgentEnvelope<serde_json::Value> {
    let local = signer.identity().peer_id.as_str().to_owned();
    signer
        .sign(
            AgentId::from_peer_path(&format!("{local}/peer-transport")).expect("sender"),
            AgentId::parse(&format!("{local}/{recipient}")).expect("recipient"),
            // Correlations are keyed across peers by the delivery front door, so two peers
            // sending at once must not share one.
            CorrelationId::new(format!("c-{}-{}", &local[..12], position.next_sequence)),
            kind,
            String::new(),
            position.next_sequence,
            NOW_MS + 60_000,
            format!("nonce-{}", position.next_sequence),
            position.prev_hash.clone(),
            serde_json::json!(body),
        )
        .expect("sign envelope")
}

fn after(envelope: &AgentEnvelope<serde_json::Value>) -> FeedPosition {
    FeedPosition {
        next_sequence: envelope.header.sequence + 1,
        prev_hash: entry_hash(&envelope.header).expect("header hash"),
    }
}

fn pull_op() -> RoomOp {
    // The encoder refuses a pull that asks for nothing, so this one asks for one entry.
    RoomOp::Pull(Pull {
        feeds: Vec::new(),
        hashes: vec![EntryHash::from_hash(Hash32::of(b"an entry"))],
        max_objects: 8,
        max_bytes: 1024,
    })
}

fn answer_of(verdict: &FrameVerdict) -> Option<&str> {
    verdict.answer()
}

fn accepted() -> String {
    RoomReply::Accepted.to_answer()
}

fn refused(class: LinkRefusal) -> String {
    RoomReply::Refused(class).to_answer()
}

// ── Rooms on disk, written by the real store ──────────────────────────────────────────────────

fn descriptor(name: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{name}-agent"),
        domain: "docs".to_owned(),
        operator_label: name.to_owned(),
        home_relay: None,
        own_limit: Budget {
            tokens: Some(5_000),
            cost_micros: None,
        },
        supported_versions: vec![1],
    }
}

/// A room of `creator`, created in `data` and bound to `session`.
fn create_room(data: &Path, session: &str, creator: &AgentSigner, at_ms: u64) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor("creator"),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: 1,
            room: None,
            author: creator.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms,
            kind: Kind::Genesis,
            body,
        },
    )
    .expect("genesis signs");
    let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
    RoomStore::create(data, session, &genesis).expect("room is created");
    genesis
}

fn open(data: &Path, genesis: &VerifiedEntry) -> RoomStore {
    RoomStore::open_verified(data, &genesis.room_id()).expect("room opens")
}

/// The creator invites `member`, `member` accepts, the creator appends the join.
fn admit(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
) -> EntryHash {
    let terms = GenesisBody::from_value(&genesis.entry().body, 1)
        .expect("genesis body reads")
        .terms();
    let mut store = open(data, genesis);
    let invite = store
        .append_local(
            creator,
            Draft {
                actor: Actor::Operator,
                at_ms: 5,
                kind: Kind::Invite,
                body: InviteBody {
                    invitee: member.identity().peer_id.clone(),
                    invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
                    invitee_relay: None,
                    terms_digest: terms.digest(),
                    issued_ms: 5,
                }
                .to_value()
                .expect("invite body"),
            },
        )
        .expect("invite is stored");
    let acceptance = sign_acceptance(
        member,
        1,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor(name),
        },
    )
    .expect("acceptance signs");
    store
        .append_local(
            creator,
            Draft {
                actor: Actor::Operator,
                at_ms: 6,
                kind: Kind::Join,
                body: JoinBody { acceptance }.to_value().expect("join body"),
            },
        )
        .expect("join is stored");
    invite.hash()
}

fn remove(data: &Path, genesis: &VerifiedEntry, creator: &AgentSigner, target: &PeerId) {
    open(data, genesis)
        .append_local(
            creator,
            Draft {
                actor: Actor::Operator,
                at_ms: 7,
                kind: Kind::Remove,
                body: RemoveBody {
                    target: target.clone(),
                }
                .to_value()
                .expect("remove body"),
            },
        )
        .expect("removal is stored");
}

// ── The real transport ────────────────────────────────────────────────────────────────────────

struct RecordingOps {
    seen: parking_lot::Mutex<Vec<(PeerId, RoomId, PermitScope)>>,
    events: mpsc::UnboundedSender<PeerId>,
}

#[async_trait]
impl RoomOps for RecordingOps {
    async fn handle(&self, permit: RoomPermit, _request: RoomRequest) -> RoomReply {
        self.seen
            .lock()
            .push((permit.peer.clone(), permit.room, permit.scope));
        let _ = self.events.send(permit.peer);
        RoomReply::Accepted
    }
}

impl RecordingOps {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<PeerId>) {
        let (events, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                seen: parking_lot::Mutex::new(Vec::new()),
                events,
            }),
            receiver,
        )
    }

    fn count(&self) -> usize {
        self.seen.lock().len()
    }
}

fn host(data: PathBuf, config: &Arc<ArcSwap<AppConfig>>) -> Arc<RoomHost> {
    Arc::new(RoomHost::new(
        data,
        Arc::clone(config),
        Arc::new(MockClock::at_wall_ms(NOW_MS)),
        Arc::new(|_| true),
    ))
}

fn rooms_config(enabled: bool) -> Arc<ArcSwap<AppConfig>> {
    let mut config = AppConfig::default();
    config.rooms.enabled = enabled;
    Arc::new(ArcSwap::from_pointee(config))
}

struct Server {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    transport: Arc<IrohPeerTransport>,
    id: PeerId,
    signer: AgentSigner,
    config: Arc<ArcSwap<AppConfig>>,
    ops: Arc<RecordingOps>,
    delivered: mpsc::UnboundedReceiver<String>,
    /// Held so the front door's receipt channel stays open: a closed one refuses the frame.
    _domain: mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
    shutdown: CancellationToken,
}

/// The server is seed 17. It creates the rooms of a test, so it is a member of each.
async fn server(paired: &[u8], enabled: bool) -> Server {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data dir");
    write_allowlist(tmp.path(), paired);
    let transport = Arc::new(
        IrohPeerTransport::bind(
            signing_key(17).to_bytes(),
            HashMap::new(),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind server"),
    );
    let id = derive_peer_endpoint_identity(&signing_key(17).verifying_key().to_bytes())
        .expect("server identity")
        .peer_id;
    let config = rooms_config(enabled);
    let (ops, _events) = RecordingOps::new();
    let (handler, delivered, domain) = front_door();
    let ingress = Arc::new(
        IrohPeerIngress::with_now(
            Arc::clone(&transport),
            handler,
            tmp.path().to_path_buf(),
            || NOW_MS,
        )
        .expect("compose ingress"),
    );
    assert!(ingress.bind_rooms(
        id.clone(),
        host(data.clone(), &config),
        Arc::clone(&ops) as Arc<dyn RoomOps>,
    ));
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Server {
        _tmp: tmp,
        data,
        transport,
        id,
        signer: signer(17),
        config,
        ops,
        delivered,
        _domain: domain,
        shutdown,
    }
}

impl Server {
    async fn stop(self) {
        self.shutdown.cancel();
        self.transport.shutdown().await.expect("shutdown server");
    }
}

struct Client {
    transport: Arc<IrohPeerTransport>,
    signer: AgentSigner,
    next: FeedPosition,
    server: PeerId,
}

impl Client {
    async fn connect(seed: u8, server: &Server) -> Self {
        let transport = Arc::new(
            IrohPeerTransport::bind(
                signing_key(seed).to_bytes(),
                HashMap::from([(
                    server.id.clone(),
                    server.transport.local_address().expect("server address"),
                )]),
                &RelayMode::Disabled,
            )
            .await
            .expect("bind client"),
        );
        transport.dial(&server.id).await.expect("dial server");
        Self {
            transport,
            signer: signer(seed),
            next: FeedPosition::start(),
            server: server.id.clone(),
        }
    }

    async fn send(&mut self, envelope: AgentEnvelope<serde_json::Value>) -> FrameVerdict {
        let verdict = self
            .transport
            .send_to(&self.server, envelope.clone())
            .await
            .expect("the connection carries the frame");
        // A refused or unanswered frame spent no position; an answered one did.
        if verdict.outcome() == FrameOutcome::Accepted {
            self.next = after(&envelope);
        }
        verdict
    }

    fn frame_to(&self, room: RoomId, to: &PeerId, op: RoomOp) -> AgentEnvelope<serde_json::Value> {
        let request = RoomRequest {
            version: 1,
            room,
            to: to.clone(),
            op,
        };
        encode_link(&self.signer, &request, &self.next, NOW_MS).expect("frame encodes")
    }

    async fn room(&mut self, room: RoomId, op: RoomOp) -> FrameVerdict {
        let to = self.server.clone();
        let envelope = self.frame_to(room, &to, op);
        self.send(envelope).await
    }

    async fn ordinary(&mut self, kind: MessageKind, body: &str) -> FrameVerdict {
        let envelope = ordinary(&self.signer, kind, &self.next, "local-recipient", body);
        self.send(envelope).await
    }
}

/// Seeds: 31 Mina (introduced, not paired), 41 Pat (paired, never invited).
const MINA: u8 = 31;
const PAT: u8 = 41;

async fn in_time<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future)
        .await
        .expect("the test finishes in bounded time")
}

#[tokio::test]
async fn paired_read() {
    in_time(async {
        let mut server = server(&[PAT], true).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );
        let room = genesis.room_id();
        let entry = ObjectBytes::entry(genesis.bytes().to_vec()).expect("entry bytes");

        // A paired peer that is not in the room can neither read nor post.
        let mut pat = Client::connect(PAT, &server).await;
        let read = pat.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&read),
            Some(refused(LinkRefusal::NotMember).as_str())
        );
        let post = pat
            .room(
                room,
                RoomOp::Push {
                    entries: vec![entry.clone()],
                },
            )
            .await;
        assert_eq!(
            answer_of(&post),
            Some(refused(LinkRefusal::NotMember).as_str())
        );
        assert_eq!(
            server.ops.count(),
            0,
            "no room operation ran for a paired stranger"
        );

        // A current member that was only introduced, and is not paired, can do both.
        let mut mina = Client::connect(MINA, &server).await;
        let read = mina.room(room, pull_op()).await;
        assert_eq!(answer_of(&read), Some(accepted().as_str()));
        let post = mina
            .room(
                room,
                RoomOp::Push {
                    entries: vec![entry],
                },
            )
            .await;
        assert_eq!(answer_of(&post), Some(accepted().as_str()));
        let seen = server.ops.seen.lock().clone();
        assert_eq!(
            seen.iter()
                .map(|(peer, _, scope)| (peer.clone(), *scope))
                .collect::<Vec<_>>(),
            vec![
                (peer_of(MINA), PermitScope::Member),
                (peer_of(MINA), PermitScope::Member)
            ]
        );
        assert!(seen.iter().all(|(_, seen_room, _)| *seen_room == room));
        assert!(
            server.delivered.try_recv().is_err(),
            "no peer message was delivered"
        );
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn next_frame() {
    in_time(async {
        let server = server(&[], true).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );
        let room = genesis.room_id();

        let mut mina = Client::connect(MINA, &server).await;
        let before = mina.room(room, pull_op()).await;
        assert_eq!(answer_of(&before), Some(accepted().as_str()));
        assert_eq!(mina.transport.active_connection_count().await, 1);

        remove(&server.data, &genesis, &server.signer, &peer_of(MINA));

        // The same open connection: the very next frame is refused, and no operation runs.
        let after_removal = mina.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&after_removal),
            Some(refused(LinkRefusal::NotMember).as_str())
        );
        assert_eq!(mina.transport.active_connection_count().await, 1);
        assert_eq!(server.ops.count(), 1);
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn room_scope() {
    in_time(async {
        let server = server(&[], true).await;
        let room_a = create_room(&server.data, "a", &server.signer, 10);
        let room_b = create_room(&server.data, "b", &server.signer, 11);
        admit(&server.data, &room_a, &server.signer, &signer(MINA), "Mina");

        let mut mina = Client::connect(MINA, &server).await;
        let in_a = mina.room(room_a.room_id(), pull_op()).await;
        assert_eq!(answer_of(&in_a), Some(accepted().as_str()));
        let in_b = mina.room(room_b.room_id(), pull_op()).await;
        assert_eq!(
            answer_of(&in_b),
            Some(refused(LinkRefusal::NotMember).as_str())
        );
        // A room that does not exist answers exactly as a room the sender is not in.
        let nowhere = RoomId::from_hash(Hash32::of(b"no such room"));
        let in_nowhere = mina.room(nowhere, pull_op()).await;
        assert_eq!(answer_of(&in_nowhere), answer_of(&in_b));
        assert_eq!(server.ops.count(), 1);
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn destination() {
    in_time(async {
        let server = server(&[], true).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );

        let mut mina = Client::connect(MINA, &server).await;
        let elsewhere = peer_of(99);
        let envelope = mina.frame_to(genesis.room_id(), &elsewhere, pull_op());
        let refused_here = mina.send(envelope).await;
        assert_eq!(
            answer_of(&refused_here),
            Some(refused(LinkRefusal::NotForThisHost).as_str())
        );
        assert_eq!(server.ops.count(), 0);
        let own = mina.room(genesis.room_id(), pull_op()).await;
        assert_eq!(answer_of(&own), Some(accepted().as_str()));
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn replay() {
    in_time(async {
        let server = server(&[], true).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );

        let mut mina = Client::connect(MINA, &server).await;
        let to = server.id.clone();
        let envelope = mina.frame_to(genesis.room_id(), &to, pull_op());
        let first = mina.send(envelope.clone()).await;
        assert_eq!(answer_of(&first), Some(accepted().as_str()));
        let again = mina
            .transport
            .send_to(&server.id, envelope)
            .await
            .expect("the connection carries the replay");
        assert_eq!(
            again.outcome(),
            FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch)
        );
        assert_eq!(server.ops.count(), 1, "the replay reached no operation");
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn member_is_only_a_room_member() {
    in_time(async {
        let mut server = server(&[PAT], true).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );
        let room = genesis.room_id();

        // Mina's room frame opens her room-scoped slot; through it nothing else passes.
        let mut mina = Client::connect(MINA, &server).await;
        assert_eq!(
            answer_of(&mina.room(room, pull_op()).await),
            Some(accepted().as_str())
        );
        for kind in [
            MessageKind::PeerMessage,
            MessageKind::Conversation,
            MessageKind::TopicGossip,
        ] {
            let verdict = mina.ordinary(kind.clone(), "smuggled").await;
            assert_eq!(
                verdict.outcome(),
                FrameOutcome::Refused(FrameRefusal::NotAdmitted),
                "{kind:?} from an introduced member"
            );
        }
        assert!(server.delivered.try_recv().is_err());

        // A paired peer keeps exactly its present rights: its peer message is delivered, and
        // pairing gives it nothing in the room.
        let mut pat = Client::connect(PAT, &server).await;
        let message = pat.ordinary(MessageKind::PeerMessage, "hello").await;
        assert_eq!(message.outcome(), FrameOutcome::Accepted);
        assert_eq!(server.delivered.recv().await.as_deref(), Some("hello"));
        let read = pat.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&read),
            Some(refused(LinkRefusal::NotMember).as_str())
        );
        server.stop().await;
    })
    .await;
}

#[tokio::test]
async fn off() {
    in_time(async {
        let server = server(&[PAT], false).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &signer(MINA),
            "Mina",
        );
        let room = genesis.room_id();
        let mut pat = Client::connect(PAT, &server).await;
        let mut mina = Client::connect(MINA, &server).await;
        let mut stranger = Client::connect(77, &server).await;

        // An admitted peer gets the named refusal; a member that is not paired and a
        // stranger get nothing at all, so neither learns the switch or the rooms.
        let named = pat.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&named),
            Some(refused(LinkRefusal::RoomsOff).as_str())
        );
        assert_eq!(
            mina.room(room, pull_op()).await.outcome(),
            FrameOutcome::Unanswered
        );
        assert_eq!(
            stranger.room(room, pull_op()).await.outcome(),
            FrameOutcome::Unanswered
        );
        assert_eq!(server.ops.count(), 0);

        // The switch is read live: turning rooms on admits the member's next frame.
        let mut on = AppConfig::default();
        on.rooms.enabled = true;
        server.config.store(Arc::new(on));
        assert_eq!(
            answer_of(&mina.room(room, pull_op()).await),
            Some(accepted().as_str())
        );
        assert_eq!(
            stranger.room(room, pull_op()).await.outcome(),
            FrameOutcome::Unanswered,
            "a stranger is still told nothing"
        );

        // And off again, on the connection that is already open.
        server.config.store(Arc::new(AppConfig::default()));
        assert_eq!(
            mina.room(room, pull_op()).await.outcome(),
            FrameOutcome::Unanswered
        );
        let named = pat.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&named),
            Some(refused(LinkRefusal::RoomsOff).as_str())
        );
        assert_eq!(server.ops.count(), 1);
        server.stop().await;
    })
    .await;
}

// ── The ingress seam, with an injected clock ──────────────────────────────────────────────────

/// An authority that lets every endpoint open a slot and admits every frame, so what these tests
/// measure is the ingress's own bounds.
struct OpenDoor {
    scope: PermitScope,
}

impl RoomAuthority for OpenDoor {
    fn enabled(&self) -> bool {
        true
    }

    fn may_open(&self, _endpoint: &PeerId) -> bool {
        true
    }

    fn authorize(
        &self,
        hop: &rustain::adapters::shared_room::wire::VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal> {
        Ok(RoomPermit {
            room: request.room,
            peer: hop.signer().clone(),
            scope: self.scope,
        })
    }
}

struct Seam {
    frames: mpsc::Sender<InboundFrame>,
    clock: Arc<AtomicI64>,
    ops: Arc<RecordingOps>,
    handled: mpsc::UnboundedReceiver<PeerId>,
    delivered: mpsc::UnboundedReceiver<String>,
    /// Held so the front door's receipt channel stays open: a closed one refuses the frame.
    _domain: mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
    local: PeerId,
    shutdown: CancellationToken,
    _tmp: tempfile::TempDir,
}

fn seam(paired: &[u8], scope: PermitScope) -> Seam {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_allowlist(tmp.path(), paired);
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let (handler, delivered, domain) = front_door();
    let (frames, inbound) = mpsc::channel(16);
    let now = Arc::clone(&clock);
    let ingress = Arc::new(IrohPeerIngress::with_inbound(
        inbound,
        handler,
        tmp.path().to_path_buf(),
        move || now.load(Ordering::SeqCst),
    ));
    let local = peer_of(17);
    let (ops, handled) = RecordingOps::new();
    assert!(ingress.bind_rooms(
        local.clone(),
        Arc::new(OpenDoor { scope }),
        Arc::clone(&ops) as Arc<dyn RoomOps>,
    ));
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Seam {
        frames,
        clock,
        ops,
        handled,
        delivered,
        _domain: domain,
        local,
        shutdown,
        _tmp: tmp,
    }
}

impl Seam {
    async fn deliver(&self, envelope: AgentEnvelope<serde_json::Value>, from: &AgentSigner) {
        self.frames
            .send(InboundFrame {
                envelope,
                peer_id: from.identity().peer_id.clone(),
                responder: None,
            })
            .await
            .expect("the ingress is listening");
    }

    fn room_frame(
        &self,
        from: &AgentSigner,
        position: &FeedPosition,
    ) -> AgentEnvelope<serde_json::Value> {
        let request = RoomRequest {
            version: 1,
            room: RoomId::from_hash(Hash32::of(b"room")),
            to: self.local.clone(),
            op: pull_op(),
        };
        encode_link(from, &request, position, NOW_MS).expect("frame encodes")
    }

    async fn handled(&mut self) -> PeerId {
        in_time(self.handled.recv())
            .await
            .expect("a room operation ran")
    }

    /// A paired peer's ordinary frame, delivered: everything sent before it has been
    /// dispatched (or dropped) by the ingress's one dispatch loop.
    async fn barrier(&mut self, paired_seed: u8, recipient: &str) {
        let from = signer(paired_seed);
        let envelope = ordinary(
            &from,
            MessageKind::PeerMessage,
            &FeedPosition::start(),
            recipient,
            "barrier",
        );
        self.deliver(envelope, &from).await;
        assert_eq!(
            in_time(self.delivered.recv()).await.as_deref(),
            Some("barrier")
        );
    }
}

#[tokio::test]
async fn slots() {
    in_time(async {
        let reserved: Vec<u8> =
            (200..200 + u8::try_from(PAIRED_SLOT_RESERVE).expect("small")).collect();
        let mut seam = seam(&reserved, PermitScope::Member);
        let room_slots = MAX_PEER_WORKERS - PAIRED_SLOT_RESERVE;

        // Far more unpaired endpoints than there are slots, each with a well-formed room frame.
        for seed in 1..=100_u8 {
            let from = signer(seed);
            let envelope = seam.room_frame(&from, &FeedPosition::start());
            seam.deliver(envelope, &from).await;
        }
        let mut admitted = std::collections::HashSet::new();
        for _ in 0..room_slots {
            admitted.insert(seam.handled().await);
        }
        assert_eq!(
            admitted.len(),
            room_slots,
            "one slot per endpoint, up to the bound"
        );

        // Every slot kept for paired peers is still there. They send room frames too: the
        // ordinary delivery registers at most ten recipients on one host.
        let mut paired = std::collections::HashSet::new();
        for seed in &reserved {
            let from = signer(*seed);
            let envelope = seam.room_frame(&from, &FeedPosition::start());
            seam.deliver(envelope, &from).await;
            paired.insert(from.identity().peer_id.clone());
        }
        for _ in &reserved {
            let served = seam.handled().await;
            assert!(paired.remove(&served), "{served} is a paired peer");
        }
        assert_eq!(seam.ops.count(), MAX_PEER_WORKERS);
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn rate() {
    in_time(async {
        let mut seam = seam(&[200], PermitScope::Member);
        let member = signer(1);
        let mut frames = Vec::new();
        let mut position = FeedPosition::start();
        for _ in 0..(ROOM_FRAMES_PER_SECOND + 5) {
            let envelope = seam.room_frame(&member, &position);
            position = after(&envelope);
            frames.push(envelope);
        }

        // One frame at a time, each taken in the same second.
        for envelope in frames.iter().take(ROOM_FRAMES_PER_SECOND as usize) {
            seam.deliver(envelope.clone(), &member).await;
            assert_eq!(seam.handled().await, member.identity().peer_id);
        }
        // Over the rate: dropped before any state is read, so the chain spends nothing.
        for envelope in frames.iter().skip(ROOM_FRAMES_PER_SECOND as usize) {
            seam.deliver(envelope.clone(), &member).await;
        }
        seam.barrier(200, "marker").await;
        assert_eq!(seam.ops.count(), ROOM_FRAMES_PER_SECOND as usize);

        // The next second takes the first dropped frame, which is still the next in the chain.
        seam.clock.store(NOW_MS + 1_000, Ordering::SeqCst);
        seam.deliver(frames[ROOM_FRAMES_PER_SECOND as usize].clone(), &member)
            .await;
        assert_eq!(seam.handled().await, member.identity().peer_id);
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn bootstrap() {
    in_time(async {
        let invite = EntryHash::from_hash(Hash32::of(b"invite"));
        let mut seam = seam(&[PAT, 200], PermitScope::Bootstrap(invite));

        // A bootstrap permit is for a paired sender: a key that is only introduced never uses it.
        let introduced = signer(MINA);
        let envelope = seam.room_frame(&introduced, &FeedPosition::start());
        seam.deliver(envelope, &introduced).await;
        seam.barrier(200, "after-introduced").await;
        assert_eq!(seam.ops.count(), 0);

        let paired = signer(PAT);
        let envelope = seam.room_frame(&paired, &FeedPosition::start());
        seam.deliver(envelope, &paired).await;
        assert_eq!(seam.handled().await, paired.identity().peer_id);
        assert_eq!(seam.ops.seen.lock()[0].2, PermitScope::Bootstrap(invite));
        seam.shutdown.cancel();
    })
    .await;
}

// ── The join, over real QUIC between full hosts (Story 28.1, slice 5) ────────────────────────
//
// Each host below is a complete room host: its own data directory, transport, ingress with a
// real authority, link, invite book and join half. Hosts reach each other by a staged direct
// route, so every invite, answer and confirmation is a signed frame through the receiver's
// ingress. A host is stopped by shutting its transport and started again over the same files:
// its address changes, its disk does not.

use rustain::adapters::shared_room::{
    Deadline, InviteBook, InviteRefusal, InviteVoid, MemberState, Monotonic, PairedGrant,
    PairedKeys, PairedRoutes, ReceivedState, RoomAction, RoomJoin, RoomLink, RoomRefusal,
    RoomRoute, RoomTransport, SentState, StoreOps, StoreRoutes, Switch, bound_room,
};
use rustain::domain::models::conversation_delivery::WriterLease;
use rustain::domain::services::pairing::{ClockReading, Hex};

const KIRA: u8 = 51;
const JOON: u8 = 32;

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

/// Sends a room frame over the route this host staged for its peer.
struct Direct(Arc<IrohPeerTransport>);

#[async_trait]
impl RoomTransport for Direct {
    async fn send_room(
        &self,
        route: &RoomRoute,
        envelope: AgentEnvelope<serde_json::Value>,
    ) -> Result<FrameVerdict, rustain::domain::ports::PeerTransportError> {
        self.0.send_to(route.peer(), envelope).await
    }
}

/// The monotonic clock of one host, with its boot.
struct Mono(parking_lot::Mutex<ClockReading>);

impl Mono {
    fn advance(&self, by: Duration) {
        self.0.lock().nanos += u64::try_from(by.as_nanos()).expect("a short duration");
    }
}

impl Monotonic for Mono {
    fn reading(&self) -> ClockReading {
        *self.0.lock()
    }
}

/// The pairings one host holds.
#[derive(Default)]
struct Pairs(parking_lot::Mutex<HashMap<PeerId, [u8; 32]>>);

impl PairedRoutes for Pairs {
    fn paired_relay(&self, peer: &PeerId) -> Option<String> {
        self.0
            .lock()
            .contains_key(peer)
            .then(|| "https://relay.example".to_owned())
    }
}

impl PairedKeys for Pairs {
    fn paired(&self, peer: &PeerId) -> Option<PairedGrant> {
        self.0.lock().get(peer).map(|key| PairedGrant {
            key: *key,
            relay: Some("https://relay.example".to_owned()),
        })
    }
}

/// The host's identity key in its data directory, where a writer's action reads it from.
fn store_identity(data: &Path, seed: u8) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = signing_key(seed).to_pkcs8_der().expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

/// What a host keeps across a stop: its files, its clocks and its pairings.
struct Disk {
    tmp: tempfile::TempDir,
    seed: u8,
    mono: Arc<Mono>,
    /// The clock the join half's retries read.
    retries: Arc<MockClock>,
    pairs: Arc<Pairs>,
}

impl Disk {
    fn new(seed: u8, paired: &[u8]) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("data")).expect("data dir");
        write_allowlist(tmp.path(), paired);
        store_identity(&tmp.path().join("data"), seed);
        let pairs = Pairs::default();
        for other in paired {
            pairs.0.lock().insert(
                peer_of(*other),
                signer(*other)
                    .identity()
                    .public_key
                    .clone()
                    .try_into()
                    .expect("a key"),
            );
        }
        Self {
            tmp,
            seed,
            mono: Arc::new(Mono(parking_lot::Mutex::new(ClockReading {
                boot: Hex([5; 16]),
                nanos: 9_000_000_000,
            }))),
            retries: Arc::new(MockClock::at_wall_ms(NOW_MS)),
            pairs: Arc::new(pairs),
        }
    }

    fn data(&self) -> PathBuf {
        self.tmp.path().join("data")
    }
}

/// One running host.
struct Host {
    id: PeerId,
    transport: Arc<IrohPeerTransport>,
    host: Arc<RoomHost>,
    book: Arc<InviteBook>,
    join: Arc<RoomJoin>,
    shutdown: CancellationToken,
    _delivered: mpsc::UnboundedReceiver<String>,
    _domain: mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
}

async fn boot(disk: &Disk) -> Host {
    let transport = Arc::new(
        IrohPeerTransport::bind(
            signing_key(disk.seed).to_bytes(),
            HashMap::new(),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind host"),
    );
    let id = peer_of(disk.seed);
    let config = rooms_config(true);
    let clock = Arc::new(MockClock::at_wall_ms(NOW_MS));
    let host = Arc::new(RoomHost::new(
        disk.data(),
        Arc::clone(&config),
        clock.clone(),
        Arc::new(|_| true),
    ));
    let book = Arc::new(InviteBook::open(&disk.data()).expect("the book opens"));
    let switch: Switch = {
        let config = Arc::clone(&config);
        Arc::new(move || config.load().rooms.enabled)
    };
    let routes =
        StoreRoutes::new(Arc::clone(&host), disk.pairs.clone()).with_book(Arc::clone(&book));
    let link = Arc::new(RoomLink::new(
        signer(disk.seed),
        Arc::new(Direct(Arc::clone(&transport))),
        Arc::new(routes),
        switch,
        clock,
        Duration::from_secs(3),
    ));
    let join = RoomJoin::new(
        Arc::clone(&host),
        Arc::clone(&link),
        Arc::clone(&book),
        signer(disk.seed),
        disk.pairs.clone(),
        disk.mono.clone(),
        disk.retries.clone(),
    );
    let ops: Arc<dyn RoomOps> =
        Arc::new(StoreOps::new(Arc::clone(&host), link).with_join(Arc::clone(&join)));
    let (handler, delivered, domain) = front_door();
    let ingress = Arc::new(
        IrohPeerIngress::with_now(
            Arc::clone(&transport),
            handler,
            disk.tmp.path().to_path_buf(),
            || NOW_MS,
        )
        .expect("compose ingress"),
    );
    assert!(ingress.bind_rooms(id.clone(), host.clone(), ops));
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Host {
        id,
        transport,
        host,
        book,
        join,
        shutdown,
        _delivered: delivered,
        _domain: domain,
    }
}

impl Host {
    async fn stop(self) {
        self.shutdown.cancel();
        self.transport.shutdown().await.expect("shutdown host");
    }

    fn members(&self, room: &RoomId) -> usize {
        self.host
            .read_room(room, |store| {
                store
                    .projected()
                    .members()
                    .iter()
                    .filter(|member| member.state == MemberState::Current)
                    .count()
            })
            .unwrap_or(0)
    }

    fn received(&self, invite: &EntryHash) -> ReceivedState {
        self.book
            .received()
            .into_iter()
            .find(|held| held.hash == *invite)
            .expect("the invite is held")
            .state
    }

    fn sent(&self, room: &RoomId, invite: &EntryHash) -> SentState {
        self.book
            .sent(room)
            .into_iter()
            .find(|held| held.hash == *invite)
            .expect("the invite was sent")
            .state
    }
}

/// Tell each host where the other is now.
async fn introduce(hosts: &[&Host]) {
    for from in hosts {
        for to in hosts {
            if from.id != to.id {
                let address = to.transport.local_address().expect("an address");
                from.transport
                    .stage_route(&to.id, &address)
                    .await
                    .expect("route is staged");
            }
        }
    }
}

/// Run every background send of every host until none is left; each host's frames are
/// answered by the others' handlers, so the order alternates.
async fn settle(hosts: &[&Host]) {
    for _ in 0..6 {
        for host in hosts {
            host.join.settled().await;
        }
    }
}

fn lease() -> WriterLease {
    WriterLease::authenticated(1)
}

#[tokio::test]
async fn waiting() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        introduce(&[&kira, &mina]).await;

        let invite = kira
            .join
            .offer(&room, &peer_of(MINA))
            .await
            .expect("offered over the real transport");
        settle(&[&kira, &mina]).await;
        assert_eq!(mina.received(&invite), ReceivedState::Open);

        // The inviter goes away. The invitee accepts and waits.
        kira.stop().await;
        let state = mina
            .join
            .accept(&invite, "session-mina", tokens(5_000))
            .await
            .expect("accepted");
        settle(&[&mina]).await;
        assert_eq!(state, ReceivedState::Waiting);
        assert_eq!(mina.received(&invite), ReceivedState::Waiting);
        assert!(
            mina.host.read_room(&room, |_| ()).is_err(),
            "no copy of the room"
        );
        assert!(
            mina.host
                .view_for(
                    "session-mina",
                    rustain::adapters::shared_room::ViewAudience::Writer
                )
                .is_err(),
            "no view of it either"
        );
        assert_eq!(
            bound_room(&mina_disk.data(), "session-mina").expect("scans"),
            None
        );
        assert!(
            !mina_disk
                .data()
                .join("shared-rooms")
                .join(room.to_hex())
                .exists(),
            "no room directory before the join is confirmed"
        );

        // The inviter returns. The same acceptance goes out on the backoff and the join is
        // confirmed: one join, the same on both hosts.
        let kira = boot(&kira_disk).await;
        introduce(&[&kira, &mina]).await;
        mina_disk.retries.advance(Duration::from_secs(61));
        mina.join.tick().await;
        settle(&[&mina, &kira, &mina]).await;

        assert_eq!(mina.received(&invite), ReceivedState::Joined);
        assert!(matches!(
            kira.sent(&room, &invite),
            SentState::Joined { .. }
        ));
        assert_eq!(kira.members(&room), 2);
        assert_eq!(mina.members(&room), 2);
        assert_eq!(
            bound_room(&mina_disk.data(), "session-mina").expect("scans"),
            Some(room)
        );
        mina.stop().await;
        kira.stop().await;
    })
    .await;
}

#[tokio::test]
async fn terms_clock() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let terms_room = create_room(&kira_disk.data(), "session-terms", &signer(KIRA), 10);
        let clock_room = create_room(&kira_disk.data(), "session-clock", &signer(KIRA), 11);
        let (terms_room, clock_room) = (terms_room.room_id(), clock_room.room_id());
        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        let joon = boot(&joon_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        let for_mina = kira
            .join
            .offer(&terms_room, &peer_of(MINA))
            .await
            .expect("offered");
        let for_joon = kira
            .join
            .offer(&clock_room, &peer_of(JOON))
            .await
            .expect("offered");
        settle(&[&kira, &mina, &joon]).await;

        // Both answer while the inviter is away.
        kira.stop().await;
        mina.join
            .accept(&for_mina, "session-mina", tokens(1_000))
            .await
            .expect("accepted");
        joon.join
            .accept(&for_joon, "session-joon", tokens(1_000))
            .await
            .expect("accepted");
        settle(&[&mina, &joon]).await;

        // While the answers wait, the creator changes the terms of one room and the other
        // invite's 24 hours pass.
        let kira = boot(&kira_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        kira.host
            .apply(
                &lease(),
                "session-terms",
                RoomAction::Terms {
                    topic: "ship the changelog".to_owned(),
                    budget: tokens(100_000),
                },
            )
            .expect("the creator changes the topic");
        kira_disk.mono.advance(Deadline::LIFE);
        for disk in [&mina_disk, &joon_disk] {
            disk.retries.advance(Duration::from_secs(61));
        }
        mina.join.tick().await;
        joon.join.tick().await;
        settle(&[&mina, &joon, &kira]).await;

        assert_eq!(
            mina.received(&for_mina),
            ReceivedState::Refused(InviteRefusal::TermsChanged),
            "the old answer is refused"
        );
        assert_eq!(
            joon.received(&for_joon),
            ReceivedState::Refused(InviteRefusal::Expired)
        );
        assert_eq!(kira.members(&terms_room), 1);
        assert_eq!(kira.members(&clock_room), 1);
        assert_eq!(kira.sent(&clock_room, &for_joon), SentState::Expired);
        assert!(mina.host.read_room(&terms_room, |_| ()).is_err());
        assert!(joon.host.read_room(&clock_room, |_| ()).is_err());
        // A change of terms voids an invite nobody answered, on both ends.
        let third = kira
            .join
            .offer(&terms_room, &peer_of(MINA))
            .await
            .expect("a fresh invite on the new terms");
        settle(&[&kira, &mina]).await;
        assert_eq!(mina.received(&third), ReceivedState::Open);
        kira.host
            .apply(
                &lease(),
                "session-terms",
                RoomAction::Terms {
                    topic: "ship the changelog".to_owned(),
                    budget: tokens(200_000),
                },
            )
            .expect("the creator changes the budget");
        kira.join.tick().await;
        settle(&[&kira, &mina]).await;
        assert_eq!(
            kira.sent(&terms_room, &third),
            SentState::Voided(InviteVoid::TermsChanged)
        );
        assert_eq!(
            mina.received(&third),
            ReceivedState::Voided(InviteVoid::TermsChanged)
        );
        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

#[tokio::test]
async fn capacity() {
    in_time(async {
        const FIRST: u8 = 60;
        const SECOND: u8 = 61;
        const THIRD: u8 = 62;
        let kira_disk = Disk::new(KIRA, &[FIRST, SECOND, THIRD]);
        let first_disk = Disk::new(FIRST, &[KIRA]);
        let second_disk = Disk::new(SECOND, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        // Fourteen members beside the creator: one place is left.
        for seed in 100..114 {
            admit(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                "Member",
            );
        }
        let kira = boot(&kira_disk).await;
        let first = boot(&first_disk).await;
        let second = boot(&second_disk).await;
        introduce(&[&kira, &first, &second]).await;
        assert_eq!(kira.members(&room), 15);
        let for_first = kira
            .join
            .offer(&room, &peer_of(FIRST))
            .await
            .expect("offered");
        let for_second = kira
            .join
            .offer(&room, &peer_of(SECOND))
            .await
            .expect("offered");
        settle(&[&kira, &first, &second]).await;

        // Two answers arrive for the last place.
        let (a, b) = tokio::join!(
            first
                .join
                .accept(&for_first, "session-first", tokens(1_000)),
            second
                .join
                .accept(&for_second, "session-second", tokens(1_000)),
        );
        a.expect("accepted");
        b.expect("accepted");
        settle(&[&first, &second, &kira, &first, &second]).await;

        let states = [first.received(&for_first), second.received(&for_second)];
        assert_eq!(
            states
                .iter()
                .filter(|state| **state == ReceivedState::Joined)
                .count(),
            1,
            "one durable join: {states:?}"
        );
        assert_eq!(
            states
                .iter()
                .filter(|state| **state == ReceivedState::Refused(InviteRefusal::RoomFull))
                .count(),
            1,
            "and one named refusal: {states:?}"
        );
        assert_eq!(kira.members(&room), 16, "the inviter still holds sixteen");
        let kinds = [kira.sent(&room, &for_first), kira.sent(&room, &for_second)];
        assert!(
            kinds
                .iter()
                .any(|state| matches!(state, SentState::Joined { .. }))
        );
        assert!(kinds.contains(&SentState::Refused(InviteRefusal::RoomFull)));
        // A seventeenth sees no place.
        assert_eq!(
            kira.join.offer(&room, &peer_of(THIRD)).await,
            Err(RoomRefusal::RoomFull)
        );
        kira.stop().await;
        first.stop().await;
        second.stop().await;
    })
    .await;
}

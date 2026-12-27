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
    FrameRefusal, FrameReply, FrameVerdict, MessageKind, PeerId, RelayMode,
};
use rustain::domain::ports::{
    AgentMessageBus, FrameResponder, InboundFrame, PeerDeliveryRecord, PeerInteractionRecorder,
    PeerTransport, RelationshipDeliveryPolicy, TransportRefusalRecord,
};
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// The wire and object capture of Task 0b is a child module, so it shares this file's fixtures.
#[path = "room_wire.rs"]
mod room_wire;

// The work of the room (Story 28.3) between real hosts.
#[path = "room_work.rs"]
mod room_work;

// Bundles, conflicts and decisions (Story 28.4) between real hosts.
#[path = "room_decide.rs"]
mod room_decide;

// The approvals that stay home (Story 28.5) between real hosts.
#[path = "room_approval.rs"]
mod room_approval;

// Spend and stop (Story 28.6) between real hosts.
#[path = "room_spend.rs"]
mod room_spend;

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
    admit_via(data, genesis, creator, member, name, None)
}

/// [`admit`] for a member whose record names `relay`, the one the other members reach it by.
fn admit_via(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
    relay: Option<&str>,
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
                    invitee_relay: relay.map(str::to_owned),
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
    /// Invites to a room of a version this build cannot serve: who, which room, which version.
    newer: parking_lot::Mutex<Vec<(PeerId, RoomId, u32)>>,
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

    async fn newer_invite(&self, from: PeerId, room: RoomId, version: u32) {
        self.newer.lock().push((from, room, version));
    }
}

impl RecordingOps {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<PeerId>) {
        let (events, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                seen: parking_lot::Mutex::new(Vec::new()),
                newer: parking_lot::Mutex::new(Vec::new()),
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
    host: Arc<RoomHost>,
    /// Where the allowlist lives.
    workspace: PathBuf,
    /// The ingress clock, in wall milliseconds; a test moves it to roll a slot's window.
    clock: Arc<AtomicI64>,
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
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let now = Arc::clone(&clock);
    let ingress = Arc::new(
        IrohPeerIngress::with_now(
            Arc::clone(&transport),
            handler,
            tmp.path().to_path_buf(),
            move || now.load(Ordering::SeqCst),
        )
        .expect("compose ingress"),
    );
    let room_host = host(data.clone(), &config);
    assert!(ingress.bind_rooms(
        id.clone(),
        Arc::clone(&room_host) as Arc<dyn RoomAuthority>,
        Arc::clone(&ops) as Arc<dyn RoomOps>,
    ));
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Server {
        clock,
        workspace: tmp.path().to_path_buf(),
        _tmp: tmp,
        data,
        transport,
        id,
        signer: signer(17),
        config,
        host: room_host,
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
    /// The server's room host, so a client can have the member hint built before it sends: the
    /// ingress refuses a room frame until the hint knows the sender.
    host: Arc<RoomHost>,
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
            host: Arc::clone(&server.host),
        }
    }

    async fn send(&mut self, envelope: AgentEnvelope<serde_json::Value>) -> FrameVerdict {
        // Builds the hint when it is due and rooms are on; the ingress would do it on a
        // blocking thread of its own, after refusing this very frame.
        RoomAuthority::refresh_members(&*self.host);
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

        // And off again, on the connection that is already open. A member that is not paired
        // has no standing now: it meets the allowlist refusal, as any unadmitted key does.
        server.config.store(Arc::new(AppConfig::default()));
        assert_eq!(
            mina.room(room, pull_op()).await.outcome(),
            FrameOutcome::Refused(FrameRefusal::NotAdmitted)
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
    seam_with(paired, Arc::new(OpenDoor { scope }))
}

fn seam_with(paired: &[u8], authority: Arc<dyn RoomAuthority>) -> Seam {
    build_seam(paired, Some(authority))
}

/// An ingress with no room door bound: what a daemon without rooms runs.
fn seam_without_rooms(paired: &[u8]) -> Seam {
    build_seam(paired, None)
}

fn build_seam(paired: &[u8], authority: Option<Arc<dyn RoomAuthority>>) -> Seam {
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
    if let Some(authority) = authority {
        assert!(ingress.bind_rooms(
            local.clone(),
            authority,
            Arc::clone(&ops) as Arc<dyn RoomOps>,
        ));
    }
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

/// An authority with a roster the test edits, a member hint that can be made stale and rebuilt
/// behind a gate, and a switch that can go off between the ingress's read and the judgment.
struct Roster {
    members: parking_lot::Mutex<std::collections::HashSet<PeerId>>,
    learned: parking_lot::Mutex<std::collections::HashSet<PeerId>>,
    stale: std::sync::atomic::AtomicBool,
    gate: parking_lot::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    started: mpsc::UnboundedSender<()>,
    done: mpsc::UnboundedSender<()>,
    off_on_authorize: std::sync::atomic::AtomicBool,
}

/// What a test holds of a gated roster: the gate and the two signals of its rebuild.
struct Rebuild {
    release: std::sync::mpsc::Sender<()>,
    started: mpsc::UnboundedReceiver<()>,
    done: mpsc::UnboundedReceiver<()>,
}

impl Roster {
    fn open(members: &[u8]) -> Arc<Self> {
        let (started, _) = mpsc::unbounded_channel();
        let (done, _) = mpsc::unbounded_channel();
        Arc::new(Self {
            members: parking_lot::Mutex::new(members.iter().map(|seed| peer_of(*seed)).collect()),
            learned: parking_lot::Mutex::new(Default::default()),
            stale: std::sync::atomic::AtomicBool::new(false),
            gate: parking_lot::Mutex::new(None),
            started,
            done,
            off_on_authorize: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Knows nobody until its hint is rebuilt, which blocks until the test releases it; the
    /// rebuild then learns `learn`.
    fn gated(learn: &[u8]) -> (Arc<Self>, Rebuild) {
        let (release, gate) = std::sync::mpsc::channel();
        let (started, started_rx) = mpsc::unbounded_channel();
        let (done, done_rx) = mpsc::unbounded_channel();
        let roster = Arc::new(Self {
            members: parking_lot::Mutex::new(Default::default()),
            learned: parking_lot::Mutex::new(learn.iter().map(|seed| peer_of(*seed)).collect()),
            stale: std::sync::atomic::AtomicBool::new(true),
            gate: parking_lot::Mutex::new(Some(gate)),
            started,
            done,
            off_on_authorize: std::sync::atomic::AtomicBool::new(false),
        });
        (
            roster,
            Rebuild {
                release,
                started: started_rx,
                done: done_rx,
            },
        )
    }
}

impl RoomAuthority for Roster {
    fn enabled(&self) -> bool {
        true
    }

    fn may_open(&self, endpoint: &PeerId) -> bool {
        self.members.lock().contains(endpoint)
    }

    fn members_stale(&self) -> bool {
        self.stale.load(Ordering::SeqCst)
    }

    fn refresh_members(&self) {
        let _ = self.started.send(());
        if let Some(gate) = self.gate.lock().take() {
            let _ = gate.recv();
        }
        let learned = std::mem::take(&mut *self.learned.lock());
        self.members.lock().extend(learned);
        self.stale.store(false, Ordering::SeqCst);
        let _ = self.done.send(());
    }

    fn authorize(
        &self,
        hop: &rustain::adapters::shared_room::wire::VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal> {
        if self.off_on_authorize.load(Ordering::SeqCst) {
            return Err(LinkRefusal::RoomsOff);
        }
        Ok(RoomPermit {
            room: request.room,
            peer: hop.signer().clone(),
            scope: PermitScope::Member,
        })
    }
}

impl Seam {
    /// Like `deliver`, but with an answer channel: `Err` on it means nothing was said.
    async fn deliver_answered(
        &self,
        envelope: AgentEnvelope<serde_json::Value>,
        from: &AgentSigner,
    ) -> tokio::sync::oneshot::Receiver<FrameReply> {
        let (responder, verdict) = FrameResponder::channel();
        self.frames
            .send(InboundFrame {
                envelope,
                peer_id: from.identity().peer_id.clone(),
                responder: Some(responder),
            })
            .await
            .expect("the ingress is listening");
        verdict
    }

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
async fn hint() {
    in_time(async {
        let (roster, mut rebuild) = Roster::gated(&[MINA]);
        let mut seam = seam_with(&[200], roster);
        let mina = signer(MINA);
        let frame = seam.room_frame(&mina, &FeedPosition::start());

        // The hint knows nobody yet: the frame is refused, and the rebuild starts off the loop.
        seam.deliver(frame.clone(), &mina).await;
        in_time(rebuild.started.recv())
            .await
            .expect("a rebuild started");
        // The rebuild is held open. A paired peer's frame does not wait for it.
        seam.barrier(200, "during-the-rebuild").await;
        assert_eq!(seam.ops.count(), 0);

        // Once it is ready, the same frame (its position was not spent) is taken.
        rebuild.release.send(()).expect("the rebuild is waiting");
        in_time(rebuild.done.recv())
            .await
            .expect("the rebuild finished");
        seam.deliver(frame, &mina).await;
        assert_eq!(seam.handled().await, mina.identity().peer_id);
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn rollover() {
    in_time(async {
        let room_slots = MAX_PEER_WORKERS - PAIRED_SLOT_RESERVE;
        let seeds: Vec<u8> = (1..=u8::try_from(room_slots).expect("small")).collect();
        let roster = Roster::open(&seeds);
        let mut seam = seam_with(&[200], Arc::clone(&roster) as Arc<dyn RoomAuthority>);

        // Every room slot is taken by a member with two frames ready.
        let mut second = Vec::new();
        for seed in &seeds {
            let from = signer(*seed);
            let first = seam.room_frame(&from, &FeedPosition::start());
            second.push(seam.room_frame(&from, &after(&first)));
            seam.deliver(first, &from).await;
        }
        for _ in &seeds {
            seam.handled().await;
        }

        // All of them are removed. Their next frame, a second later, starts a new window: the
        // frame is refused like any unadmitted peer's and the slot is given back with it.
        roster.members.lock().clear();
        seam.clock.store(NOW_MS + 1_000, Ordering::SeqCst);
        for (seed, frame) in seeds.iter().zip(second) {
            seam.deliver(frame, &signer(*seed)).await;
        }
        seam.barrier(200, "after-the-removals").await;
        assert_eq!(
            seam.ops.count(),
            room_slots,
            "no removed member was served again"
        );

        // A newly introduced member gets a slot at once. Held by dead slots it would not.
        let newcomer = signer(150);
        roster
            .members
            .lock()
            .insert(newcomer.identity().peer_id.clone());
        let frame = seam.room_frame(&newcomer, &FeedPosition::start());
        seam.deliver(frame, &newcomer).await;
        assert_eq!(seam.handled().await, newcomer.identity().peer_id);
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn became_paired() {
    in_time(async {
        let roster = Roster::open(&[MINA]);
        let mut seam = seam_with(&[200], roster);
        let mina = signer(MINA);
        let burst = ROOM_FRAMES_PER_SECOND as usize + 5;
        let mut frames = Vec::new();
        let mut position = FeedPosition::start();
        for _ in 0..(ROOM_FRAMES_PER_SECOND as usize + burst) {
            let envelope = seam.room_frame(&mina, &position);
            position = after(&envelope);
            frames.push(envelope);
        }

        // A member: one second of frames fills its window.
        for envelope in frames.iter().take(ROOM_FRAMES_PER_SECOND as usize) {
            seam.deliver(envelope.clone(), &mina).await;
            seam.handled().await;
        }

        // It is paired now. With the next window its next frame gives it a paired slot, which
        // has no room rate: more than a room window's worth is taken in one second.
        write_allowlist(seam._tmp.path(), &[200, MINA]);
        seam.clock.store(NOW_MS + 1_000, Ordering::SeqCst);
        for envelope in frames.iter().skip(ROOM_FRAMES_PER_SECOND as usize) {
            seam.deliver(envelope.clone(), &mina).await;
            seam.handled().await;
        }
        assert_eq!(seam.ops.count(), frames.len());
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn switch_race() {
    in_time(async {
        let roster = Roster::open(&[MINA]);
        roster.off_on_authorize.store(true, Ordering::SeqCst);
        let seam = seam_with(&[PAT], roster);

        // The switch went off between the ingress's read and the judgment. A paired sender is
        // told; one that is only introduced hears nothing.
        let pat = signer(PAT);
        let envelope = seam.room_frame(&pat, &FeedPosition::start());
        let told = in_time(seam.deliver_answered(envelope, &pat).await)
            .await
            .expect("a paired sender is answered");
        assert_eq!(
            told.answer.as_deref(),
            Some(refused(LinkRefusal::RoomsOff).as_str())
        );
        let mina = signer(MINA);
        let envelope = seam.room_frame(&mina, &FeedPosition::start());
        let silent = in_time(seam.deliver_answered(envelope, &mina).await).await;
        assert!(silent.is_err(), "an introduced sender is told nothing");
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn without_rooms() {
    in_time(async {
        // No room door bound: a paired peer, then revoked, then a window after window.
        let seam = seam_without_rooms(&[PAT]);
        let pat = signer(PAT);
        let mut position = FeedPosition::start();
        let first = ordinary(&pat, MessageKind::PeerMessage, &position, "r", "one");
        position = after(&first);
        let taken = in_time(seam.deliver_answered(first, &pat).await)
            .await
            .expect("answered");
        assert_eq!(taken.outcome, FrameOutcome::Accepted);

        write_allowlist(seam._tmp.path(), &[]);
        for step in 1..=3_i64 {
            seam.clock.store(NOW_MS + step * 1_000, Ordering::SeqCst);
            let envelope = ordinary(&pat, MessageKind::PeerMessage, &position, "r", "later");
            let reply = in_time(seam.deliver_answered(envelope, &pat).await)
                .await
                .expect("a revoked peer is answered in every window");
            assert_eq!(
                reply.outcome,
                FrameOutcome::Refused(FrameRefusal::NotAdmitted),
                "window {step}"
            );
        }

        // A room frame from the same revoked key is refused as any other kind.
        let request = RoomRequest {
            version: 1,
            room: RoomId::from_hash(Hash32::of(b"room")),
            to: seam.local.clone(),
            op: pull_op(),
        };
        let frame = encode_link(&pat, &request, &position, NOW_MS).expect("frame encodes");
        let reply = in_time(seam.deliver_answered(frame, &pat).await)
            .await
            .expect("answered");
        assert_eq!(
            reply.outcome,
            FrameOutcome::Refused(FrameRefusal::NotAdmitted)
        );
        seam.shutdown.cancel();
    })
    .await;
}

#[tokio::test]
async fn revoked() {
    in_time(async {
        let mut server = server(&[PAT], false).await;
        let genesis = create_room(&server.data, "s", &server.signer, 10);
        let room = genesis.room_id();
        let mut pat = Client::connect(PAT, &server).await;

        // Rooms off: a paired peer is told so, and holds its slot.
        let named = pat.room(room, pull_op()).await;
        assert_eq!(
            answer_of(&named),
            Some(refused(LinkRefusal::RoomsOff).as_str())
        );

        // Revoked, it meets the allowlist refusal for a room frame as for any other kind, and
        // the same frame can be sent again: nothing of it was committed to the replay window.
        write_allowlist(&server.workspace, &[]);
        let to = server.id.clone();
        let envelope = pat.frame_to(room, &to, pull_op());
        for _ in 0..2 {
            let verdict = pat.send(envelope.clone()).await;
            assert_eq!(
                verdict.outcome(),
                FrameOutcome::Refused(FrameRefusal::NotAdmitted)
            );
            assert!(
                verdict.answer().is_none(),
                "no room answer for a revoked key"
            );
        }
        let ordinary = pat.ordinary(MessageKind::PeerMessage, "x").await;
        assert_eq!(
            ordinary.outcome(),
            FrameOutcome::Refused(FrameRefusal::NotAdmitted)
        );
        // Window after window, with rooms off, every frame of a revoked peer is still refused
        // with the allowlist refusal: no slot is judged again, none is dropped, no frame goes
        // unanswered.
        for step in 1..=3 {
            server.clock.store(NOW_MS + step * 1_000, Ordering::SeqCst);
            let verdict = pat.send(envelope.clone()).await;
            assert_eq!(
                verdict.outcome(),
                FrameOutcome::Refused(FrameRefusal::NotAdmitted),
                "window {step}"
            );
        }

        // Paired again, the very same frame is a fresh one: it is answered, so the refusals
        // above spent no position.
        write_allowlist(&server.workspace, &[PAT]);
        let verdict = pat.send(envelope.clone()).await;
        assert_eq!(
            answer_of(&verdict),
            Some(refused(LinkRefusal::RoomsOff).as_str())
        );

        // With rooms on, a revoked key that is no member meets the same refusal.
        let mut on = AppConfig::default();
        on.rooms.enabled = true;
        server.config.store(Arc::new(on));
        write_allowlist(&server.workspace, &[]);
        let to = server.id.clone();
        let next = pat.frame_to(room, &to, pull_op());
        let verdict = pat.send(next.clone()).await;
        assert_eq!(
            verdict.outcome(),
            FrameOutcome::Refused(FrameRefusal::NotAdmitted)
        );
        assert_eq!(server.ops.count(), 0);
        assert!(server.delivered.try_recv().is_err());
        server.stop().await;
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
    Deadline, EntryStatus, InviteBook, InviteRefusal, InviteVoid, Member, MemberState, Monotonic,
    PairedGrant, PairedKeys, PairedRoutes, Post, ReceivedState, RecordOutcome, RefusalReason,
    RefusedBody, RoomAction, RoomJoin, RoomLink, RoomRefusal, RoomRoute, RoomSync, RoomTransport,
    SentState, StoreOps, StoreRoutes, Switch, VoidReason, bound_room, record_outcome,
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
    sync: Arc<RoomSync>,
    /// The link this host sends its frames through.
    link: Arc<RoomLink>,
    /// The approval fallback's frames, in both directions; its backend is bound by the test.
    approvals: Arc<rustain::adapters::shared_room::ApprovalLink>,
    /// The clock the link's retries and the sync schedule read.
    clock: Arc<MockClock>,
    shutdown: CancellationToken,
    _delivered: mpsc::UnboundedReceiver<String>,
    _domain: mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
}

async fn boot(disk: &Disk) -> Host {
    boot_with(disk, rooms_config(true)).await
}

/// [`boot`] over the live configuration `config`.
async fn boot_with(disk: &Disk, config: Arc<ArcSwap<AppConfig>>) -> Host {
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
    let clock = Arc::new(MockClock::at_wall_ms(NOW_MS));
    let host = Arc::new(RoomHost::new(
        disk.data(),
        Arc::clone(&config),
        clock.clone(),
        Arc::new(|_| true),
    ));
    // A daemon builds the hint that admits an introduced member's first frame when it is
    // composed, not on that frame.
    host.refresh_members();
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
        clock.clone(),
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
    let approvals =
        rustain::adapters::shared_room::ApprovalLink::new(Arc::clone(&host), Arc::clone(&link));
    let store_ops = StoreOps::new(Arc::clone(&host), Arc::clone(&link))
        .with_join(Arc::clone(&join))
        .with_approvals(Arc::clone(&approvals));
    let sync = Arc::clone(store_ops.sync());
    assert!(host.bind_presence(Arc::clone(sync.presence())));
    let ops: Arc<dyn RoomOps> = Arc::new(store_ops);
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
        sync,
        link,
        approvals,
        clock,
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
        kira_disk
            .mono
            .advance(Deadline::LIFE + Duration::from_secs(1));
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

// ── Catch-up over real QUIC (Story 28.1, slice 6) ─────────────────────────────────────────────
//
// The sync half of each host is driven by the test: one pass is one `cycle`, and a pass ends
// when every send every host started has finished. The retry clock of each host is its own
// injected one, so a host that was away owes its statements on the backoff and the test says
// when the time has passed.

const RELAY: &str = "https://relay.example";

/// Every send every host started has finished.
async fn drain(hosts: &[&Host]) {
    for _ in 0..3 {
        for host in hosts {
            host.join.settled().await;
            host.sync.settled().await;
        }
    }
}

/// One pass of `host`'s sync half, and the sends it and the others started.
async fn pass(host: &Host, all: &[&Host]) {
    host.sync.cycle().await;
    drain(all).await;
}

/// Passes of every host until the exchange has nothing left to say.
async fn quiesce(hosts: &[&Host]) {
    for _ in 0..6 {
        for host in hosts {
            pass(host, hosts).await;
        }
    }
}

/// Each host looks at the rooms on its disk, as it does when the daemon starts.
async fn start_all(hosts: &[&Host]) {
    for host in hosts {
        host.sync.start().await;
    }
    drain(hosts).await;
}

/// `to` holds the room `from` holds now, bound to `session`.
fn replicate(from: &Path, to: &Path, session: &str, genesis: &VerifiedEntry) {
    let source = open(from, genesis);
    RoomStore::create(to, session, genesis).expect("replica is created");
    let mut replica = open(to, genesis);
    for entry in source.set().iter() {
        if entry.hash() != genesis.hash() {
            replica.ingest(entry.clone()).expect("entry is replicated");
        }
    }
}

/// `who` writes a chat into its own feed on `data`, behind its host's back.
fn write_chat(data: &Path, genesis: &VerifiedEntry, who: &AgentSigner, words: &str) {
    open(data, genesis)
        .append_local(
            who,
            Draft {
                actor: Actor::Operator,
                at_ms: 7,
                kind: Kind::Chat,
                body: serde_json::json!({ "text": words }),
            },
        )
        .expect("chat is stored");
}

/// The writer of `host` posts `words`; the post's entry hash.
fn posted(host: &Host, room: &RoomId, session: &str, words: &str) -> EntryHash {
    host.host
        .apply(
            &lease(),
            session,
            RoomAction::Post {
                text: words.to_owned(),
                names: Vec::new(),
                reply_to: None,
            },
        )
        .expect("the writer posts");
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .posts()
                .iter()
                .find(|post| post.text == words)
                .map(|post| post.entry)
        })
        .expect("the room is held")
        .expect("the post is in the record")
}

/// The valid posts of the room, in room order.
fn chats(host: &Host, room: &RoomId) -> Vec<String> {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .posts()
                .iter()
                .filter(|post| post.status == EntryStatus::Valid)
                .map(|post| post.text.clone())
                .collect()
        })
        .expect("the room is held")
}

/// What `who`'s own evidence says about `entry`, on `host`'s copy.
fn outcome(host: &Host, room: &RoomId, entry: EntryHash, who: u8) -> RecordOutcome {
    host.host
        .read_room(room, |store| {
            record_outcome(store.projected(), entry, peer_of(who))
        })
        .expect("the room is held")
}

#[tokio::test]
async fn three_missed() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
            admit_via(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                name,
                Some(RELAY),
            );
        }
        replicate(
            &kira_disk.data(),
            &mina_disk.data(),
            "session-mina",
            &genesis,
        );
        replicate(
            &kira_disk.data(),
            &joon_disk.data(),
            "session-joon",
            &genesis,
        );
        let held_by_joon = open(&joon_disk.data(), &genesis).set().len();

        // The docs host (Joon) is away. Kira writes, Mina reads and answers, Kira reads that.
        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        introduce(&[&kira, &mina]).await;
        start_all(&[&kira, &mina]).await;
        let first = posted(&kira, &room, "session-kira", "A1");
        quiesce(&[&kira, &mina]).await;
        let second = posted(&mina, &room, "session-mina", "B1");
        quiesce(&[&kira, &mina]).await;
        let third = posted(&kira, &room, "session-kira", "A2");
        quiesce(&[&kira, &mina]).await;
        assert_eq!(chats(&mina, &room), ["A1", "B1", "A2"]);
        assert_eq!(
            outcome(&kira, &room, first, MINA),
            RecordOutcome::Stored,
            "Mina's statement covers the post"
        );
        assert_eq!(
            outcome(&kira, &room, first, JOON),
            RecordOutcome::Pending,
            "nothing from the member that is away"
        );

        // Joon restarts: what it missed is the three entries, and no more.
        let joon = boot(&joon_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        for host in [&kira, &mina] {
            host.clock.advance(Duration::from_secs(61));
        }
        start_all(&[&joon]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        let (held, waiting) = joon
            .host
            .read_room(&room, |store| (store.set().len(), store.pending_len()))
            .expect("the room is held");
        assert_eq!(held, held_by_joon + 3, "exactly the three it missed");
        assert_eq!(waiting, 0);
        assert_eq!(chats(&joon, &room), ["A1", "B1", "A2"]);
        for entry in [first, second, third] {
            assert_eq!(outcome(&kira, &room, entry, JOON), RecordOutcome::Stored);
        }

        // Joon signs a refusal of the first post: that member's outcome is the refusal, and
        // Mina's stays stored.
        open(&joon_disk.data(), &genesis)
            .append_local(
                &signer(JOON),
                Draft {
                    actor: Actor::Operator,
                    at_ms: 9,
                    kind: Kind::Refused,
                    body: RefusedBody {
                        target: first,
                        reason: RefusalReason::NotMember,
                    }
                    .to_value()
                    .expect("refusal body"),
                },
            )
            .expect("the refusal is signed");
        quiesce(&[&kira, &mina, &joon]).await;
        assert_eq!(
            outcome(&kira, &room, first, JOON),
            RecordOutcome::Refused(RefusalReason::NotMember)
        );
        assert_eq!(outcome(&kira, &room, first, MINA), RecordOutcome::Stored);
        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

/// Whether `host`'s copy of the room counts `who` a current member.
fn is_current(host: &Host, room: &RoomId, who: u8) -> bool {
    host.host
        .read_room(room, |store| {
            store.projected().current_member(&peer_of(who)).is_some()
        })
        .expect("the room is held")
}

#[tokio::test]
async fn leave_reaches_all() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
            admit_via(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                name,
                Some(RELAY),
            );
        }
        replicate(
            &kira_disk.data(),
            &mina_disk.data(),
            "session-mina",
            &genesis,
        );
        replicate(
            &kira_disk.data(),
            &joon_disk.data(),
            "session-joon",
            &genesis,
        );

        // Joon's host is away when Mina leaves, through the action the screen uses.
        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        introduce(&[&kira, &mina]).await;
        start_all(&[&kira, &mina]).await;
        quiesce(&[&kira, &mina]).await;
        mina.host
            .apply(&lease(), "session-mina", RoomAction::Leave)
            .expect("Mina leaves");
        quiesce(&[&kira, &mina]).await;
        assert!(!is_current(&mina, &room, MINA));
        assert!(!is_current(&kira, &room, MINA), "Kira was handed the leave");

        // Mina's host restarts, and Joon's comes back: the leave still reaches it, from Mina.
        mina.stop().await;
        let mina = boot(&mina_disk).await;
        let joon = boot(&joon_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        assert!(is_current(&joon, &room, MINA));
        mina.clock.advance(Duration::from_secs(61));
        start_all(&[&mina, &joon]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        assert!(!is_current(&joon, &room, MINA), "Joon was handed the leave");

        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

#[tokio::test]
async fn remove_reaches_removed() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
            admit_via(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                name,
                Some(RELAY),
            );
        }
        replicate(
            &kira_disk.data(),
            &mina_disk.data(),
            "session-mina",
            &genesis,
        );
        replicate(
            &kira_disk.data(),
            &joon_disk.data(),
            "session-joon",
            &genesis,
        );

        // Mina's host is away when Kira removes her, through the action the screen uses.
        let kira = boot(&kira_disk).await;
        let joon = boot(&joon_disk).await;
        introduce(&[&kira, &joon]).await;
        start_all(&[&kira, &joon]).await;
        quiesce(&[&kira, &joon]).await;
        // Joon posts while Mina is away, and Kira reads it before the removal: the removal
        // rests on it.
        posted(&joon, &room, "session-joon", "J");
        quiesce(&[&kira, &joon]).await;
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Remove {
                    target: peer_of(MINA),
                },
            )
            .expect("Kira removes Mina");
        quiesce(&[&kira, &joon]).await;
        assert!(!is_current(&joon, &room, MINA), "Joon learned it");

        // Mina's host comes back: nobody counts it a member, yet Kira hands it the removal.
        let mina = boot(&mina_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        assert!(is_current(&mina, &room, MINA));
        kira.clock.advance(Duration::from_secs(61));
        start_all(&[&mina]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        assert!(!is_current(&mina, &room, MINA), "Mina's copy is read-only");
        assert_eq!(
            chats(&mina, &room),
            ["J"],
            "what the removal rests on came with it"
        );
        let waiting = mina
            .host
            .read_room(&room, |store| store.pending_len())
            .expect("the room is held");
        assert_eq!(waiting, 0, "the removal is folded, not parked");
        assert!(
            mina.host
                .apply(
                    &lease(),
                    "session-mina",
                    RoomAction::Post {
                        text: "too late".to_owned(),
                        names: Vec::new(),
                        reply_to: None,
                    },
                )
                .is_err(),
            "a removed member cannot say anything"
        );

        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

#[tokio::test]
async fn cold_pull() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
            admit_via(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                name,
                Some(RELAY),
            );
        }
        // Joon holds the room as it was admitted; Mina holds two posts more; Kira a third that
        // nobody else has.
        replicate(
            &kira_disk.data(),
            &joon_disk.data(),
            "session-joon",
            &genesis,
        );
        write_chat(&kira_disk.data(), &genesis, &signer(KIRA), "P1");
        write_chat(&kira_disk.data(), &genesis, &signer(KIRA), "P2");
        replicate(
            &kira_disk.data(),
            &mina_disk.data(),
            "session-mina",
            &genesis,
        );
        write_chat(&kira_disk.data(), &genesis, &signer(KIRA), "P3");

        // Kira is down. Mina and Joon are not paired with each other: the record introduced
        // them. Both start cold, and the one that has the history serves the other.
        let mina = boot(&mina_disk).await;
        let joon = boot(&joon_disk).await;
        introduce(&[&mina, &joon]).await;
        start_all(&[&mina, &joon]).await;
        quiesce(&[&mina, &joon]).await;
        assert_eq!(chats(&joon, &room), ["P1", "P2"]);
        assert_eq!(chats(&mina, &room), ["P1", "P2"]);

        // Kira returns: what only it held is taken by both.
        let kira = boot(&kira_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        for host in [&mina, &joon] {
            host.clock.advance(Duration::from_secs(61));
        }
        start_all(&[&kira]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        for host in [&kira, &mina, &joon] {
            assert_eq!(chats(host, &room), ["P1", "P2", "P3"]);
        }
        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

/// Append to the creator's feed of `genesis`' room one entry of a kind no profile knows. It
/// is signed by the creator, on the right chain: only its kind is outside the profile.
fn plant_unknown_kind(data: &Path, genesis: &VerifiedEntry, creator_seed: u8) {
    use ed25519_dalek::Signer as _;
    use std::io::Write as _;
    let room = genesis.room_id();
    let feeds = data.join("shared-rooms").join(room.to_hex()).join("feeds");
    let file = std::fs::read_dir(&feeds)
        .expect("the feeds directory")
        .next()
        .expect("a feed")
        .expect("a readable entry")
        .path();
    let mut entry: serde_json::Value =
        serde_json::from_slice(genesis.bytes()).expect("the genesis is JSON");
    entry["kind"] = "wake".into();
    entry["room"] = room.to_hex().into();
    entry["membership"] = room.to_hex().into();
    entry["prev"] = room.to_hex().into();
    entry["seq"] = 1.into();
    entry["sig"] = serde_json::Value::Null;
    let unsigned = serde_json::to_vec(&entry).expect("canonical bytes");
    let mut message = b"rustain.room.entry.".to_vec();
    message.push(1);
    message.extend_from_slice(&(unsigned.len() as u64).to_be_bytes());
    message.extend_from_slice(&unsigned);
    let signature = signing_key(creator_seed).sign(&message);
    entry["sig"] = URL_SAFE_NO_PAD.encode(signature.to_bytes()).into();
    let mut line = serde_json::to_vec(&entry).expect("canonical bytes");
    line.push(b'\n');
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .expect("the feed opens")
        .write_all(&line)
        .expect("the entry is appended");
}

#[tokio::test]
async fn unknown_kind() {
    in_time(async {
        // A frame of a room version this build does not implement: the sender is told the
        // receiver needs another build, and no operation runs.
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
        let local = mina.signer.identity().peer_id.as_str().to_owned();
        let text = format!(
            r#"{{"op":{{"pull":{{"feeds":[],"hashes":[],"max_bytes":1024,"max_objects":8}}}},"room":"{}","to":"{}","v":99}}"#,
            genesis.room_id().to_hex(),
            server.id.as_str()
        );
        let envelope = mina
            .signer
            .sign(
                AgentId::from_peer_path(&format!("{local}/room-link")).expect("sender"),
                AgentId::from_peer_path(&format!("{local}/room-link-peer")).expect("recipient"),
                CorrelationId::new("room-newer".to_owned()),
                MessageKind::Room,
                String::new(),
                mina.next.next_sequence,
                NOW_MS + 60_000,
                "nonce-newer".to_owned(),
                mina.next.prev_hash.clone(),
                serde_json::Value::String(text),
            )
            .expect("the frame signs");
        let verdict = mina.send(envelope).await;
        assert_eq!(
            answer_of(&verdict),
            Some(refused(LinkRefusal::UnsupportedVersion).as_str())
        );
        assert_eq!(server.ops.count(), 0, "no operation ran");
        server.stop().await;

        // A signed entry outside the profile, found after a restart: the room whose record
        // holds it is closed, and a room beside it works.
        let disk = Disk::new(KIRA, &[]);
        let halted = create_room(&disk.data(), "session-a", &signer(KIRA), 10);
        let other = create_room(&disk.data(), "session-b", &signer(KIRA), 11);
        let kira = boot(&disk).await;
        assert!(kira.host.read_room(&halted.room_id(), |_| ()).is_ok());
        kira.stop().await;
        plant_unknown_kind(&disk.data(), &halted, KIRA);
        let kira = boot(&disk).await;
        assert!(
            kira.host.read_room(&halted.room_id(), |_| ()).is_err(),
            "authority is not evaluated past a kind this build does not know"
        );
        let post = |session: &str| {
            kira.host.apply(
                &lease(),
                session,
                RoomAction::Post {
                    text: "hello".to_owned(),
                    names: Vec::new(),
                    reply_to: None,
                },
            )
        };
        assert_eq!(post("session-a").unwrap_err(), RoomRefusal::RoomUnreadable);
        post("session-b").expect("the other room is unaffected");
        assert!(kira.host.read_room(&other.room_id(), |_| ()).is_ok());
        kira.stop().await;
    })
    .await;
}

#[tokio::test]
async fn big_room() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        // The creator's feed is two hundred entries long: past what one frame carries.
        let mut store = open(&kira_disk.data(), &genesis);
        for n in 0..200 {
            store
                .append_local(
                    &signer(KIRA),
                    Draft {
                        actor: Actor::Operator,
                        at_ms: 7,
                        kind: Kind::Chat,
                        body: serde_json::json!({ "text": format!("note {n}") }),
                    },
                )
                .expect("chat is stored");
        }
        drop(store);

        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        introduce(&[&kira, &mina]).await;
        let invite = kira
            .join
            .offer(&room, &peer_of(MINA))
            .await
            .expect("a long record can be offered");
        settle(&[&kira, &mina]).await;
        mina.join
            .accept(&invite, "session-mina", tokens(1_000))
            .await
            .expect("accepted");
        settle(&[&mina, &kira, &mina]).await;

        assert_eq!(mina.received(&invite), ReceivedState::Joined);
        assert_eq!(mina.members(&room), 2);
        assert_eq!(
            chats(&mina, &room).len(),
            200,
            "the whole proof came, page by page"
        );
        kira.stop().await;
        mina.stop().await;
    })
    .await;
}

/// The members and posts of `host`'s copy of `room`.
fn summary(host: &Host, room: &RoomId) -> (Vec<Member>, Vec<Post>) {
    host.host
        .read_room(room, |store| {
            let projection = store.projected();
            (projection.members().to_vec(), projection.posts().to_vec())
        })
        .expect("the room is held")
}

#[tokio::test]
async fn removal_orders() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA, JOON, PAT]);
        let others: Vec<Disk> = [MINA, JOON, PAT]
            .into_iter()
            .map(|seed| Disk::new(seed, &[KIRA]))
            .collect();
        let genesis = create_room(&kira_disk.data(), "session-kira", &signer(KIRA), 10);
        let room = genesis.room_id();
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon"), (PAT, "Pat")] {
            admit_via(
                &kira_disk.data(),
                &genesis,
                &signer(KIRA),
                &signer(seed),
                name,
                Some(RELAY),
            );
        }
        for (disk, session) in others
            .iter()
            .zip(["session-mina", "session-joon", "session-pat"])
        {
            replicate(&kira_disk.data(), &disk.data(), session, &genesis);
        }
        let [mina_disk, joon_disk, pat_disk] = [&others[0], &others[1], &others[2]];

        let kira = boot(&kira_disk).await;
        let mina = boot(mina_disk).await;
        let joon = boot(joon_disk).await;
        let first = [&kira, &mina, &joon];
        introduce(&first).await;
        start_all(&first).await;

        // Concurrent: the creator removes Mina while Mina posts, neither having read the other.
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Remove {
                    target: peer_of(MINA),
                },
            )
            .expect("the creator removes Mina");
        posted(&mina, &room, "session-mina", "concurrent");

        // Joon reads the post, then the removal.
        pass(&mina, &first).await;
        pass(&joon, &first).await;
        assert_eq!(chats(&joon, &room), ["concurrent"]);
        pass(&kira, &first).await;
        pass(&joon, &first).await;
        assert!(chats(&joon, &room).is_empty(), "the removal voids the post");

        // Pat is late: it reads the removal from Kira first, and the post, which it can no
        // longer have from Mina, from Joon.
        let pat = boot(pat_disk).await;
        let all = [&kira, &mina, &joon, &pat];
        introduce(&all).await;
        for host in [&kira, &joon] {
            host.clock.advance(Duration::from_secs(61));
        }
        start_all(&[&pat]).await;
        pass(&kira, &all).await;
        pass(&pat, &all).await;
        assert!(
            summary(&pat, &room).1.is_empty(),
            "only the removal has arrived"
        );
        pass(&joon, &all).await;
        pass(&pat, &all).await;
        quiesce(&[&kira, &joon, &pat]).await;

        let (joon_members, joon_posts) = summary(&joon, &room);
        let (pat_members, pat_posts) = summary(&pat, &room);
        assert_eq!(joon_members, pat_members);
        assert_eq!(joon_posts, pat_posts);
        assert_eq!(joon_posts.len(), 1);
        assert!(matches!(
            joon_posts[0].status,
            EntryStatus::Void(found) if found.reason == VoidReason::Removed
        ));
        assert!(joon_members.iter().any(|member| {
            member.peer == peer_of(MINA) && matches!(member.state, MemberState::Removed { .. })
        }));
        for host in [kira, mina, joon, pat] {
            host.stop().await;
        }
    })
    .await;
}

#[tokio::test]
async fn terms_orders() {
    in_time(async {
        let kira_disk = Disk::new(KIRA, &[MINA]);
        let mina_disk = Disk::new(MINA, &[KIRA]);
        let joon_disk = Disk::new(JOON, &[KIRA]);
        let answered_first = create_room(&kira_disk.data(), "session-kira-1", &signer(KIRA), 10);
        let terms_first = create_room(&kira_disk.data(), "session-kira-2", &signer(KIRA), 11);
        let (one, two) = (answered_first.room_id(), terms_first.room_id());
        for (genesis, session) in [
            (&answered_first, "session-joon-1"),
            (&terms_first, "session-joon-2"),
        ] {
            admit_via(
                &kira_disk.data(),
                genesis,
                &signer(KIRA),
                &signer(JOON),
                "Joon",
                Some(RELAY),
            );
            replicate(&kira_disk.data(), &joon_disk.data(), session, genesis);
        }
        let kira = boot(&kira_disk).await;
        let mina = boot(&mina_disk).await;
        let joon = boot(&joon_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        start_all(&[&kira, &mina, &joon]).await;

        // Room one: Mina's acceptance reaches Kira, and then the terms change.
        let invite_one = kira
            .join
            .offer(&one, &peer_of(MINA))
            .await
            .expect("offered");
        settle(&[&kira, &mina]).await;
        mina.join
            .accept(&invite_one, "session-mina-1", tokens(1_000))
            .await
            .expect("accepted");
        settle(&[&mina, &kira, &mina]).await;
        assert_eq!(mina.received(&invite_one), ReceivedState::Joined);
        kira.host
            .apply(
                &lease(),
                "session-kira-1",
                RoomAction::Terms {
                    topic: "ship the changelog".to_owned(),
                    budget: tokens(100_000),
                },
            )
            .expect("the creator changes the topic");

        // Room two: the terms change, and then Mina's acceptance reaches Kira.
        let invite_two = kira
            .join
            .offer(&two, &peer_of(MINA))
            .await
            .expect("offered");
        settle(&[&kira, &mina]).await;
        kira.stop().await;
        mina.join
            .accept(&invite_two, "session-mina-2", tokens(1_000))
            .await
            .expect("accepted");
        settle(&[&mina]).await;
        let kira = boot(&kira_disk).await;
        introduce(&[&kira, &mina, &joon]).await;
        kira.host
            .apply(
                &lease(),
                "session-kira-2",
                RoomAction::Terms {
                    topic: "ship the changelog".to_owned(),
                    budget: tokens(100_000),
                },
            )
            .expect("the creator changes the topic");
        mina_disk.retries.advance(Duration::from_secs(61));
        mina.join.tick().await;
        settle(&[&mina, &kira, &joon]).await;
        assert_eq!(
            mina.received(&invite_two),
            ReceivedState::Refused(InviteRefusal::TermsChanged)
        );

        // However the two arrived, every member holding the room ends with the same record.
        start_all(&[&kira]).await;
        for host in [&mina, &joon] {
            host.clock.advance(Duration::from_secs(61));
        }
        quiesce(&[&kira, &mina, &joon]).await;
        let record = |host: &Host, room: &RoomId| {
            host.host
                .read_room(room, |store| {
                    let projection = store.projected();
                    (
                        projection.members().to_vec(),
                        projection.terms().0.digest(),
                        projection.invites().to_vec(),
                        projection.refusals().to_vec(),
                    )
                })
                .expect("the room is held")
        };
        for room in [&one, &two] {
            assert_eq!(record(&kira, room), record(&joon, room));
        }
        assert_eq!(kira.members(&one), 3, "Mina joined the first room");
        assert_eq!(joon.members(&one), 3);
        assert_eq!(kira.members(&two), 2, "and never the second");
        assert_eq!(joon.members(&two), 2);
        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
    })
    .await;
}

// ── The production send path over a real relay (review L-03) ──────────────────────────────────

/// The frame a host sends through `IrohRoomTransport`, `send_room_frame` and the real route
/// source, over a self-hosted relay: it arrives and is answered, no route, pin, address,
/// cached connection or journal line is left on the sender, and a route whose relay the
/// sender did not configure is refused before anything is dialed. (A key that is not the
/// peer's cannot be made into a route at all: `link_tests` pins that.)
#[cfg(all(feature = "relay-server", feature = "p2p-test-utils", debug_assertions))]
mod production_send {
    use super::*;
    use rustain::adapters::cli::relay::serve::{ServeArgs, ServePlan};
    use rustain::adapters::relay_config::load_workspace_relay_config;
    use rustain::adapters::relay_server::{RelayExit, serve, spawn_relay};
    use rustain::adapters::shared_room::{RoomLink, SendError, StoreRoutes, Switch};
    use rustain::domain::clock::SystemClock;
    use rustain::domain::models::FrameReply;
    use rustain::domain::ports::{PeerAddress, PeerTransportError};
    use rustain::domain::services::peer_reach_filter::describe_reach;
    use rustain::infrastructure::paths::workspace_relay_config_path;
    use rustain::infrastructure::runtime::peer_bridge::{IrohRoomTransport, WorkspacePairedRoutes};

    const SENDER: u8 = 81;
    const MEMBER: u8 = 82;
    const OUTSIDER: u8 = 83;

    fn serve_args(cert: &Path, key: &Path, https: Option<String>) -> ServeArgs {
        ServeArgs {
            http_addr: Some("127.0.0.1:0".to_owned()),
            https_addr: Some(https.unwrap_or_else(|| "127.0.0.1:0".to_owned())),
            quic_addr: Some("127.0.0.1:0".to_owned()),
            hostname: Some("127.0.0.1".to_owned()),
            cert: Some(cert.to_path_buf()),
            key: Some(key.to_path_buf()),
            dev: false,
            print_service_unit: false,
            admission_workspace: None,
            open: true,
        }
    }

    /// The files under `root` with their sizes.
    fn tree(root: &Path) -> Vec<(String, u64)> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u64)>) {
            let Ok(items) = std::fs::read_dir(dir) else {
                return;
            };
            for item in items.flatten() {
                let meta = item.metadata().expect("metadata reads");
                if meta.is_dir() {
                    walk(&item.path(), root, out);
                } else {
                    let path = item.path();
                    let name = path.strip_prefix(root).expect("under root").display();
                    out.push((name.to_string(), meta.len()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    /// This endpoint's first own address that names a relay: the wait is on the address
    /// watcher's event, never on a delay.
    async fn await_relay_address(transport: &IrohPeerTransport) -> PeerAddress {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let watcher = transport.republish_address_on_change(cancel.clone(), move |address| {
            let _ = tx.send(address);
        });
        tokio::pin!(watcher);
        loop {
            tokio::select! {
                () = &mut watcher => panic!("the watcher ended before a relay was established"),
                received = rx.recv() => {
                    let address = received.expect("the watcher sink is alive");
                    if describe_reach(&address)
                        .iter()
                        .any(|rendered| rendered.starts_with("relay "))
                    {
                        cancel.cancel();
                        return address;
                    }
                }
            }
        }
    }

    fn request(room: RoomId, to: PeerId, genesis: &VerifiedEntry) -> RoomRequest {
        RoomRequest {
            version: 1,
            room,
            to,
            op: RoomOp::Push {
                entries: vec![ObjectBytes::entry(genesis.bytes().to_vec()).expect("an entry")],
            },
        }
    }

    #[tokio::test]
    async fn a_room_frame_crosses_the_relay_and_leaves_nothing_behind() {
        in_time(async {
            let tls = tempfile::tempdir().expect("tls dir");
            let certificate = rcgen::generate_simple_self_signed(vec![
                "localhost".to_owned(),
                "127.0.0.1".to_owned(),
            ])
            .expect("a self-signed certificate");
            let (cert, key) = (tls.path().join("relay.crt"), tls.path().join("relay.key"));
            std::fs::write(&cert, certificate.cert.pem()).expect("certificate");
            std::fs::write(&key, certificate.signing_key.serialize_pem()).expect("key");
            let relay = spawn_relay(&ServePlan::resolve(&serve_args(&cert, &key, None)).unwrap())
                .await
                .expect("our own relay starts");
            let bound = relay.https_addr().expect("the relay listener is bound");
            let url = ServePlan::resolve(&serve_args(&cert, &key, Some(bound.to_string())))
                .expect("a plan naming the bound port")
                .shareable_url()
                .expect("the URL its own client keeps");

            // The sender's workspace configures that relay and nothing else.
            let workspace = tempfile::tempdir().expect("workspace");
            let config = workspace_relay_config_path(workspace.path());
            std::fs::create_dir_all(config.parent().expect("parent")).expect("mkdir");
            std::fs::write(
                &config,
                serde_json::json!({ "mode": "configured", "relays": [url] }).to_string(),
            )
            .expect("relay.json");
            let mode = || load_workspace_relay_config(&config).mode();

            // The member's host is on the relay and answers what arrives.
            let member = Arc::new(
                IrohPeerTransport::bind_without_direct_paths(
                    signing_key(MEMBER).to_bytes(),
                    HashMap::new(),
                    &mode(),
                )
                .await
                .expect("bind the member"),
            );
            let mut inbound = member.inbound().expect("inbound");
            await_relay_address(&member).await;
            let receive = tokio::spawn(async move {
                let mut frame = inbound.recv().await.expect("a frame arrives");
                let responder = frame.responder.take().expect("an answer channel");
                responder.answer(FrameReply {
                    outcome: FrameOutcome::Accepted,
                    expected: None,
                    answer: Some(accepted()),
                });
                frame.envelope
            });

            // The sender's room: the member is named by the relay it reaches, an outsider by
            // one the sender did not configure.
            let data = tempfile::tempdir().expect("data dir");
            let creator = signer(SENDER);
            let genesis = create_room(data.path(), "session-send", &creator, 1);
            admit_via(
                data.path(),
                &genesis,
                &creator,
                &signer(MEMBER),
                "Mina",
                Some(&url),
            );
            admit_via(
                data.path(),
                &genesis,
                &creator,
                &signer(OUTSIDER),
                "Pat",
                Some("https://not-configured.example/"),
            );
            let live = rooms_config(true);
            let rooms = host(data.path().to_path_buf(), &live);
            let sender = Arc::new(
                IrohPeerTransport::bind_without_direct_paths(
                    signing_key(SENDER).to_bytes(),
                    HashMap::new(),
                    &mode(),
                )
                .await
                .expect("bind the sender"),
            );
            let switch: Switch = Arc::new(|| true);
            let link = RoomLink::new(
                creator.clone(),
                Arc::new(IrohRoomTransport(Arc::clone(&sender))),
                Arc::new(StoreRoutes::new(
                    rooms,
                    Arc::new(WorkspacePairedRoutes::new(workspace.path().to_path_buf())),
                )),
                switch,
                Arc::new(SystemClock::default()),
                WAIT,
            );
            // Every read of the authority takes the roster lock (`.rustain/p2p.json.lock`, the
            // decision's own barrier), so the lock file belongs to the baseline: one ordinary
            // read first, then the trees that a send must leave as they are.
            let _ =
                rustain::adapters::peer_authority::admission(workspace.path(), &peer_of(MEMBER));
            let (files, rooms_dir) = (tree(workspace.path()), tree(data.path()));
            let nothing_left = |sender: &IrohPeerTransport, who: &PeerId| {
                assert!(!sender.has_route(who), "no route was installed");
                assert!(sender.route_rev(who).is_none());
            };

            // A member reached through the configured relay: it arrives, signed as a room
            // frame, and the answer is the member's.
            let to = request(genesis.room_id(), peer_of(MEMBER), &genesis);
            let route = link.route(&to).await.expect("a current member");
            assert_eq!(route.relay(), url);
            let reply = link.send(&route, to).await.expect("the frame is answered");
            assert_eq!(reply, RoomReply::Accepted);
            let envelope = receive.await.expect("the member's task");
            assert_eq!(envelope.header.kind, MessageKind::Room);
            nothing_left(&sender, &peer_of(MEMBER));
            assert_eq!(
                sender.active_connection_count().await,
                0,
                "no cached connection"
            );
            assert_eq!(
                tree(workspace.path()),
                files,
                "no pin, address or journal line"
            );
            assert_eq!(tree(data.path()), rooms_dir, "the room itself is untouched");

            // A member whose only relay is one this host did not configure: refused by the
            // transport before any dial.
            let to = request(genesis.room_id(), peer_of(OUTSIDER), &genesis);
            let route = link.route(&to).await.expect("a current member");
            let refused = link.send(&route, to).await;
            assert!(
                matches!(
                    refused,
                    Err(SendError::Transport(PeerTransportError::Address(_)))
                ),
                "{refused:?}"
            );
            nothing_left(&sender, &peer_of(OUTSIDER));
            assert_eq!(sender.active_connection_count().await, 0);
            assert_eq!(tree(workspace.path()), files);

            sender.shutdown().await.expect("shutdown the sender");
            member.shutdown().await.expect("shutdown the member");
            assert_eq!(
                serve(relay, std::future::ready(())).await,
                RelayExit::Cancelled
            );
        })
        .await;
    }
}

/// The frame text of an invite to a room of version `version`: the version-independent envelope
/// and an operation body this build cannot read.
fn newer_text(to: &PeerId, room: RoomId, version: u32) -> String {
    format!(
        r#"{{"op":{{"invite":{{"anything":[1,2]}}}},"room":"{room}","to":"{}","v":{version}}}"#,
        to.as_str()
    )
}

#[tokio::test]
async fn newer_version() {
    in_time(async {
        let server = server(&[PAT], true).await;
        let room = RoomId::from_hash(Hash32::of(b"a newer room"));
        let text = newer_text(&server.id, room, 9);

        // A paired inviter is refused with the reason, and the host is told the invite exists.
        let mut pat = Client::connect(PAT, &server).await;
        let verdict = pat.ordinary(MessageKind::Room, &text).await;
        assert_eq!(
            answer_of(&verdict),
            Some(refused(LinkRefusal::UnsupportedVersion).as_str())
        );
        assert_eq!(
            server.ops.newer.lock().clone(),
            vec![(peer_of(PAT), room, 9)],
            "only what the envelope shows"
        );
        assert_eq!(server.ops.count(), 0, "no room operation ran");

        // Rooms off: the paired sender is still refused, and nothing is kept.
        server.config.store(Arc::new({
            let mut config = AppConfig::default();
            config.rooms.enabled = false;
            config
        }));
        let verdict = pat.ordinary(MessageKind::Room, &text).await;
        assert_eq!(
            answer_of(&verdict),
            Some(refused(LinkRefusal::UnsupportedVersion).as_str())
        );
        assert_eq!(server.ops.newer.lock().len(), 1);
        server.stop().await;
    })
    .await;
}

// ── Story 28.8: the room outlives its creator ─────────────────────────────────────────────────
//
// Rooms of version 3 over real iroh QUIC between real hosts (a room host, a join half, a sync
// half and an ingress each), written to disk by the real store. Every row of the witness ledger
// that names `net/` is here; the screens are the terminal witnesses'.

mod outlives {
    use super::*;
    use rustain::adapters::shared_room::{
        AgentSay, Phase, Profile, Projection, Role, VerifiedSet, Void, fold,
    };

    /// The newest profile: the talking room that outlives its creator.
    const V4: u16 = 4;
    const PEARL: u8 = 33;
    const OTHER: u8 = 99;
    /// What a room of the co-operator profile says of one entry.
    type Statuses = Vec<(String, Option<EntryStatus>)>;

    fn descriptor3(name: &str) -> MemberDescriptor {
        MemberDescriptor {
            supported_versions: vec![1, V4],
            ..descriptor(name)
        }
    }

    /// A room of version 3 of `creator`, created in `data` and bound to `session`.
    fn create3(data: &Path, session: &str, creator: &AgentSigner, at_ms: u64) -> VerifiedEntry {
        let body = GenesisBody {
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: Budget {
                tokens: Some(100_000),
                cost_micros: None,
            },
            creator: descriptor3("creator"),
        }
        .to_value()
        .expect("genesis body");
        let signed = sign_entry(
            creator,
            UnsignedEntry {
                v: V4,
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

    /// The creator invites `member` by the relay the others reach it by; it accepts; the creator
    /// appends the join.
    fn admit3(
        data: &Path,
        genesis: &VerifiedEntry,
        creator: &AgentSigner,
        member: &AgentSigner,
        name: &str,
    ) {
        let terms = GenesisBody::from_value(&genesis.entry().body, V4)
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
                        invitee_relay: Some(RELAY.to_owned()),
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
            V4,
            UnsignedAcceptance {
                invite: invite.hash(),
                terms_digest: terms.digest(),
                descriptor: descriptor3(name),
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
    }

    /// `who` writes one entry of `kind` into its own feed on `data`, behind its host's back.
    fn write3(
        data: &Path,
        genesis: &VerifiedEntry,
        who: &AgentSigner,
        kind: Kind,
        body: serde_json::Value,
    ) -> VerifiedEntry {
        open(data, genesis)
            .append_local(
                who,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 20,
                    kind,
                    body,
                },
            )
            .expect("the entry is written")
    }

    fn member_body(who: u8) -> serde_json::Value {
        serde_json::json!({ "member": peer_of(who) })
    }

    /// A room of Kira (creator), Mina and Joon, each member holding a replica.
    struct Three {
        kira: Disk,
        mina: Disk,
        joon: Disk,
        genesis: VerifiedEntry,
        room: RoomId,
    }

    fn three() -> Three {
        three_pairing_mina(&[KIRA])
    }

    /// As [`three`], with Mina paired with `mina_pairs`.
    fn three_pairing_mina(mina_pairs: &[u8]) -> Three {
        let kira = Disk::new(KIRA, &[MINA, JOON]);
        let mina = Disk::new(MINA, mina_pairs);
        let joon = Disk::new(JOON, &[KIRA]);
        let genesis = create3(&kira.data(), "session-kira", &signer(KIRA), 10);
        for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
            admit3(&kira.data(), &genesis, &signer(KIRA), &signer(seed), name);
        }
        Three {
            room: genesis.room_id(),
            kira,
            mina,
            joon,
            genesis,
        }
    }

    impl Three {
        /// Everyone holds the room as it was admitted.
        fn replicate(&self) {
            replicate(
                &self.kira.data(),
                &self.mina.data(),
                "session-mina",
                &self.genesis,
            );
            replicate(
                &self.kira.data(),
                &self.joon.data(),
                "session-joon",
                &self.genesis,
            );
        }
    }

    fn creator_of(host: &Host, room: &RoomId) -> PeerId {
        host.host
            .read_room(room, |store| store.projected().creator().clone())
            .expect("the room is held")
    }

    fn projection_of<R>(host: &Host, room: &RoomId, read: impl FnOnce(&Projection) -> R) -> R {
        host.host
            .read_room(room, |store| read(store.projected()))
            .expect("the room is held")
    }

    fn status_of_post(host: &Host, room: &RoomId, words: &str) -> Option<EntryStatus> {
        projection_of(host, room, |projection| {
            projection
                .posts()
                .iter()
                .find(|post| post.text == words)
                .map(|post| post.status)
        })
    }

    /// What every host's record says about the room's people and posts, to be compared.
    fn record_of(host: &Host, room: &RoomId) -> (Vec<(PeerId, MemberState)>, Statuses, Phase) {
        projection_of(host, room, |projection| {
            (
                projection
                    .members()
                    .iter()
                    .map(|member| (member.peer.clone(), member.state))
                    .collect(),
                projection
                    .posts()
                    .iter()
                    .map(|post| (post.text.clone(), Some(post.status)))
                    .collect(),
                projection.phase(),
            )
        })
    }

    fn mediator_of(host: &Host, room: &RoomId) -> PeerId {
        projection_of(host, room, |projection| projection.mediator().clone())
    }

    fn summaries_of(host: &Host, room: &RoomId) -> Vec<(PeerId, String)> {
        projection_of(host, room, |projection| {
            projection
                .summaries()
                .iter()
                .map(|summary| (summary.author.clone(), summary.text.clone()))
                .collect()
        })
    }

    fn summary(words: &str) -> AgentSay {
        AgentSay::Summary {
            text: words.to_owned(),
            covers: Vec::new(),
        }
    }

    /// Kira hands the room to Mina (after `before` ran on Kira's host), and Joon's host learns
    /// it from Mina. Returns the two hosts that are left.
    async fn handed_over(rig: &Three, before: impl FnOnce(&Host)) -> (Host, Host) {
        rig.replicate();
        let kira = boot(&rig.kira).await;
        let mina = boot(&rig.mina).await;
        introduce(&[&kira, &mina]).await;
        start_all(&[&kira, &mina]).await;
        quiesce(&[&kira, &mina]).await;
        before(&kira);
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::LeaveForGood {
                    successor: Some(peer_of(MINA)),
                },
            )
            .expect("the creator names a successor");
        pass(&kira, &[&kira, &mina]).await;
        kira.stop().await;
        let joon = boot(&rig.joon).await;
        introduce(&[&mina, &joon]).await;
        mina.clock.advance(Duration::from_secs(61));
        start_all(&[&joon]).await;
        quiesce(&[&mina, &joon]).await;
        (mina, joon)
    }

    // ── A-11 · the successor is the room's mediator ────────────────────────────────────────

    #[tokio::test]
    async fn successor_becomes_default_mediator() {
        in_time(async {
            let rig = three();
            let (mina, joon) = handed_over(&rig, |kira| {
                assert_eq!(mediator_of(kira, &rig.room), peer_of(KIRA));
            })
            .await;
            for host in [&mina, &joon] {
                assert_eq!(mediator_of(host, &rig.room), peer_of(MINA));
            }
            mina.host
                .agent_say("session-mina", summary("decided: ship it"))
                .expect("the successor's agent mediates");
            quiesce(&[&mina, &joon]).await;
            assert_eq!(
                summaries_of(&joon, &rig.room),
                vec![(peer_of(MINA), "decided: ship it".to_owned())],
                "a summary of the new creator counts on every host"
            );
            assert_eq!(
                joon.host
                    .agent_say("session-joon", summary("me too"))
                    .unwrap_err(),
                RoomRefusal::NotMediator,
                "no other member's agent mediates"
            );
            mina.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-14 · a mediator the creator named stays through a succession ─────────────────────

    #[tokio::test]
    async fn explicit_mediator_survives_succession() {
        in_time(async {
            let rig = three();
            let (mina, joon) = handed_over(&rig, |kira| {
                kira.host
                    .apply(
                        &lease(),
                        "session-kira",
                        RoomAction::Mediator {
                            member: peer_of(JOON),
                            item: None,
                        },
                    )
                    .expect("the creator names a mediator");
            })
            .await;
            for host in [&mina, &joon] {
                assert_eq!(creator_of(host, &rig.room), peer_of(MINA));
                assert_eq!(
                    mediator_of(host, &rig.room),
                    peer_of(JOON),
                    "the creator's choice outlives the creator"
                );
            }
            joon.host
                .agent_say("session-joon", summary("from the one Kira named"))
                .expect("the named mediator still mediates");
            assert_eq!(
                mina.host
                    .agent_say("session-mina", summary("from the new creator"))
                    .unwrap_err(),
                RoomRefusal::NotMediator,
                "the new creator's agent is not the mediator while the choice stands"
            );
            quiesce(&[&mina, &joon]).await;
            assert_eq!(
                summaries_of(&mina, &rig.room),
                vec![(peer_of(JOON), "from the one Kira named".to_owned())]
            );
            // The new creator may change it.
            mina.host
                .apply(
                    &lease(),
                    "session-mina",
                    RoomAction::Mediator {
                        member: peer_of(MINA),
                        item: None,
                    },
                )
                .expect("the creator the room has now names the mediator");
            quiesce(&[&mina, &joon]).await;
            assert_eq!(mediator_of(&joon, &rig.room), peer_of(MINA));
            mina.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-10 · a succession reaches every host ─────────────────────────────────────────────

    #[tokio::test]
    async fn succession_reaches_every_host() {
        in_time(async {
            let rig = three();
            rig.replicate();
            let kira = boot(&rig.kira).await;
            let mina = boot(&rig.mina).await;
            introduce(&[&kira, &mina]).await;
            start_all(&[&kira, &mina]).await;
            quiesce(&[&kira, &mina]).await;

            // A successor must be a current member.
            let stranger = kira.host.apply(
                &lease(),
                "session-kira",
                RoomAction::LeaveForGood {
                    successor: Some(peer_of(OTHER)),
                },
            );
            assert_eq!(stranger.unwrap_err(), RoomRefusal::NotSuccessor);

            // Kira leaves for good, naming Mina, and her daemon is stopped at once.
            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::LeaveForGood {
                        successor: Some(peer_of(MINA)),
                    },
                )
                .expect("the creator names a successor");
            let stale = kira.host.apply(
                &lease(),
                "session-kira",
                RoomAction::Terms {
                    topic: "still mine".to_owned(),
                    budget: tokens(1),
                },
            );
            assert!(stale.is_err(), "the former creator's action is refused");
            pass(&kira, &[&kira, &mina]).await;
            kira.stop().await;

            // Joon's host starts afterwards and learns it from Mina.
            let joon = boot(&rig.joon).await;
            introduce(&[&mina, &joon]).await;
            mina.clock.advance(Duration::from_secs(61));
            start_all(&[&joon]).await;
            quiesce(&[&mina, &joon]).await;
            for host in [&mina, &joon] {
                assert_eq!(creator_of(host, &rig.room), peer_of(MINA));
                assert!(!is_current(host, &rig.room, KIRA), "the founder left");
            }

            // The successor appoints with no acceptance, and the others see it.
            mina.host
                .apply(
                    &lease(),
                    "session-mina",
                    RoomAction::Appoint {
                        member: peer_of(JOON),
                    },
                )
                .expect("the new creator appoints");
            quiesce(&[&mina, &joon]).await;
            let role = projection_of(&joon, &rig.room, |p| p.role_of(&peer_of(JOON)));
            assert_eq!(role, Some(Role::CoOperator));
            mina.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-12, A-13 · the archive, in either order ──────────────────────────────────────────

    /// Kira archives the room while Joon, who has not heard, posts. The two reach the others in
    /// the order `kira_first` says. What every host ends with is returned.
    async fn archive_run(kira_first: bool) -> Vec<(Statuses, Phase)> {
        let rig = three();
        rig.replicate();
        {
            let kira = boot(&rig.kira).await;
            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::LeaveForGood { successor: None },
                )
                .expect("the creator archives the room");
            kira.stop().await;
        }
        {
            let joon = boot(&rig.joon).await;
            posted(&joon, &rig.room, "session-joon", "unaware");
            joon.stop().await;
        }
        let mina = boot(&rig.mina).await;
        let (first, second) = if kira_first {
            (&rig.kira, &rig.joon)
        } else {
            (&rig.joon, &rig.kira)
        };
        let early = boot(first).await;
        introduce(&[&mina, &early]).await;
        start_all(&[&mina, &early]).await;
        quiesce(&[&mina, &early]).await;
        let late = boot(second).await;
        introduce(&[&mina, &early, &late]).await;
        for host in [&mina, &early] {
            host.clock.advance(Duration::from_secs(61));
        }
        start_all(&[&late]).await;
        quiesce(&[&mina, &early, &late]).await;
        let mut seen = Vec::new();
        for host in [&mina, &early, &late] {
            let (_, statuses, phase) = record_of(host, &rig.room);
            seen.push((statuses, phase));
        }
        for host in [&mina, &early, &late] {
            assert_eq!(
                status_of_post(host, &rig.room, "unaware"),
                Some(EntryStatus::Void(Void {
                    reason: rustain::adapters::shared_room::VoidReason::Archived,
                    by: status_by(host, &rig.room, "unaware"),
                })),
                "refused because of the archive, whatever arrived first"
            );
        }
        mina.stop().await;
        early.stop().await;
        late.stop().await;
        seen
    }

    fn status_by(host: &Host, room: &RoomId, words: &str) -> Option<EntryHash> {
        match status_of_post(host, room, words) {
            Some(EntryStatus::Void(found)) => found.by,
            _ => None,
        }
    }

    #[tokio::test]
    async fn archive_race_both_orders() {
        in_time(async {
            let kira_first = archive_run(true).await;
            let joon_first = archive_run(false).await;
            for held in kira_first.iter().chain(&joon_first) {
                assert!(matches!(held.1, Phase::Archived { .. }));
            }
            // The two worlds differ in who held what first; the record they end with is one.
            assert_eq!(kira_first[0].0, joon_first[0].0);
            assert_eq!(kira_first[0], kira_first[1]);
            assert_eq!(kira_first[1], kira_first[2]);
            assert_eq!(joon_first[0], joon_first[2]);
        })
        .await;
    }

    // ── A-6, A-7 · a removal voided by a concurrent withdrawal, in either order ────────────

    async fn restored_run(kira_first: bool) -> Vec<(Vec<(PeerId, MemberState)>, usize)> {
        let rig = three();
        let appoint = write3(
            &rig.kira.data(),
            &rig.genesis,
            &signer(KIRA),
            Kind::CoopAppoint,
            member_body(MINA),
        );
        rig.replicate();
        // Concurrently: Kira withdraws Mina; Mina, who has not heard, removes Joon. Each acts
        // through the host's own action, which names the causes its entry has seen.
        {
            let kira = boot(&rig.kira).await;
            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::Withdraw {
                        member: peer_of(MINA),
                    },
                )
                .expect("the creator withdraws the role");
            kira.stop().await;
        }
        {
            let mina = boot(&rig.mina).await;
            mina.host
                .apply(
                    &lease(),
                    "session-mina",
                    RoomAction::Remove {
                        target: peer_of(JOON),
                    },
                )
                .expect("a co-operator removes a member");
            mina.stop().await;
        }
        let _ = appoint;
        let kira = boot(&rig.kira).await;
        let mina = boot(&rig.mina).await;
        let joon = boot(&rig.joon).await;
        let (first, second): (&Host, &Host) = if kira_first {
            (&kira, &joon)
        } else {
            (&joon, &kira)
        };
        introduce(&[&mina, first]).await;
        start_all(&[&mina, first]).await;
        quiesce(&[&mina, first]).await;
        introduce(&[&kira, &mina, &joon]).await;
        for host in [&mina, first] {
            host.clock.advance(Duration::from_secs(61));
        }
        start_all(&[second]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        let mut seen = Vec::new();
        for host in [&kira, &mina, &joon] {
            let (members, _, _) = record_of(host, &rig.room);
            let restored = projection_of(host, &rig.room, |p| p.restorations().len());
            seen.push((members, restored));
        }
        kira.stop().await;
        mina.stop().await;
        joon.stop().await;
        seen
    }

    #[tokio::test]
    async fn restored_both_orders() {
        in_time(async {
            let a = restored_run(true).await;
            let b = restored_run(false).await;
            for held in a.iter().chain(&b) {
                assert_eq!(held.1, 1, "Joon is given back, with its reason");
                let joon = held
                    .0
                    .iter()
                    .find(|(peer, _)| *peer == peer_of(JOON))
                    .expect("Joon is on the roster");
                assert_eq!(joon.1, MemberState::Current, "Joon is a member again");
            }
            for world in [&a, &b] {
                assert_eq!(world[0], world[1], "every host holds one record");
                assert_eq!(world[1], world[2]);
            }
            assert_eq!(a[0], b[0], "whichever arrived first");
        })
        .await;
    }

    // ── A-4 · nobody removes the creator ───────────────────────────────────────────────────

    #[tokio::test]
    async fn coop_removes_creator_refused() {
        in_time(async {
            let rig = three();
            let appoint = write3(
                &rig.kira.data(),
                &rig.genesis,
                &signer(KIRA),
                Kind::CoopAppoint,
                member_body(MINA),
            );
            rig.replicate();
            // Mina's host refuses to write it; a forged entry is signed by hand, on her feed.
            let refused = open(&rig.mina.data(), &rig.genesis).append_local(
                &signer(MINA),
                Draft {
                    actor: Actor::Operator,
                    at_ms: 20,
                    kind: Kind::Remove,
                    body: serde_json::json!({ "target": peer_of(KIRA) }),
                },
            );
            assert!(refused.is_err(), "the acting host judges its own copy");
            let join = open(&rig.mina.data(), &rig.genesis)
                .projected()
                .current_member(&peer_of(MINA))
                .and_then(|member| member.joined)
                .expect("Mina's join");
            let mut deps = vec![join, appoint.hash()];
            deps.sort();
            let forged = sign_entry(
                &signer(MINA),
                UnsignedEntry {
                    v: V4,
                    room: Some(rig.room),
                    author: peer_of(MINA),
                    membership: Some(*join.as_hash()),
                    seq: 0,
                    prev: None,
                    deps,
                    actor: Actor::Operator,
                    at_ms: 21,
                    kind: Kind::Remove,
                    body: RemoveBody {
                        target: peer_of(KIRA),
                    }
                    .to_value()
                    .expect("remove body"),
                },
            )
            .expect("the forged entry is signed");
            let forged = verify_entry(forged.as_bytes()).expect("it is a valid object");

            let kira = boot(&rig.kira).await;
            let mina = boot(&rig.mina).await;
            let joon = boot(&rig.joon).await;
            introduce(&[&kira, &mina, &joon]).await;
            for host in [&kira, &mina, &joon] {
                host.host
                    .ingest(&rig.room, forged.clone())
                    .expect("any member's entry is stored; the fold judges it");
            }
            start_all(&[&kira, &mina, &joon]).await;
            quiesce(&[&kira, &mina, &joon]).await;
            for host in [&kira, &mina, &joon] {
                assert_eq!(creator_of(host, &rig.room), peer_of(KIRA));
                assert!(is_current(host, &rig.room, KIRA), "Kira is still a member");
                let status = host
                    .host
                    .read_room(&rig.room, |store| store.projected().status(&forged.hash()))
                    .expect("the room is held");
                assert!(
                    matches!(status, Some(EntryStatus::Void(_))),
                    "every host judges the removal void: {status:?}"
                );
            }
            kira.stop().await;
            mina.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-3 · a co-operator's removal reaches the removed member and the creator ───────────

    #[tokio::test]
    async fn coop_remove_next_frame() {
        in_time(async {
            let rig = three();
            write3(
                &rig.kira.data(),
                &rig.genesis,
                &signer(KIRA),
                Kind::CoopAppoint,
                member_body(MINA),
            );
            rig.replicate();
            let kira = boot(&rig.kira).await;
            let mina = boot(&rig.mina).await;
            let joon = boot(&rig.joon).await;
            introduce(&[&kira, &mina, &joon]).await;
            start_all(&[&kira, &mina, &joon]).await;
            quiesce(&[&kira, &mina, &joon]).await;

            let before = posted(&joon, &rig.room, "session-joon", "before");
            quiesce(&[&kira, &mina, &joon]).await;
            mina.host
                .apply(
                    &lease(),
                    "session-mina",
                    RoomAction::Remove {
                        target: peer_of(JOON),
                    },
                )
                .expect("a co-operator removes a member");
            for host in [&kira, &mina, &joon] {
                host.clock.advance(Duration::from_secs(61));
            }
            quiesce(&[&mina, &kira, &joon]).await;

            for host in [&kira, &mina, &joon] {
                assert!(!is_current(host, &rig.room, JOON), "removed on every host");
            }
            assert_eq!(
                status_of_post(&kira, &rig.room, "before"),
                Some(EntryStatus::Valid),
                "earlier history stays"
            );
            let _ = before;
            // Joon's host knows it is out: its next post is refused where it is written.
            let again = joon.host.apply(
                &lease(),
                "session-joon",
                RoomAction::Post {
                    text: "after".to_owned(),
                    names: Vec::new(),
                    reply_to: None,
                },
            );
            assert!(again.is_err());
            kira.stop().await;
            mina.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-5 · an invite of a withdrawn co-operator never becomes a join ────────────────────

    #[tokio::test]
    async fn withdrawn_invite_no_join() {
        in_time(async {
            let (rig, pearl_disk) = with_pearl();
            let kira = boot(&rig.kira).await;
            let mina = boot(&rig.mina).await;
            let pearl = boot(&pearl_disk).await;
            introduce(&[&kira, &mina, &pearl]).await;
            start_all(&[&kira, &mina]).await;
            quiesce(&[&kira, &mina]).await;

            // Mina, a co-operator, invites Pearl; the invite is open on Pearl's host.
            let invite = mina
                .join
                .offer(&rig.room, &peer_of(PEARL))
                .await
                .expect("a co-operator invites");
            settle(&[&mina, &pearl, &kira]).await;
            assert_eq!(pearl.received(&invite), ReceivedState::Open);

            // The creator withdraws Mina; Mina's host hears of it; then Pearl accepts.
            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::Withdraw {
                        member: peer_of(MINA),
                    },
                )
                .expect("the creator withdraws the role");
            quiesce(&[&kira, &mina]).await;
            pearl
                .join
                .accept(&invite, "session-pearl", tokens(1_000))
                .await
                .expect("Pearl answers the card");
            settle(&[&pearl, &mina, &kira]).await;

            assert_eq!(
                pearl.received(&invite),
                ReceivedState::Refused(InviteRefusal::NotAuthority),
                "Mina's host reads the role now, not the one it invited under"
            );
            assert!(
                pearl.host.read_room(&rig.room, |_| ()).is_err(),
                "Pearl holds nothing of the room"
            );
            assert_eq!(mina.members(&rig.room), 3, "no join was appended");
            assert_eq!(kira.members(&rig.room), 3);
            let kinds = |host: &Host| {
                host.host
                    .read_room(&rig.room, |store| {
                        store
                            .set()
                            .iter()
                            .filter(|entry| entry.entry().kind == Kind::Join)
                            .count()
                    })
                    .expect("the room is held")
            };
            assert_eq!(kinds(&mina), 2, "Mina's and Joon's, and no third");
            kira.stop().await;
            mina.stop().await;
            pearl.stop().await;
        })
        .await;
    }

    /// Pearl, paired with Mina only, beside the three: Mina is a co-operator everywhere.
    fn with_pearl() -> (Three, Disk) {
        let rig = three_pairing_mina(&[KIRA, PEARL]);
        write3(
            &rig.kira.data(),
            &rig.genesis,
            &signer(KIRA),
            Kind::CoopAppoint,
            member_body(MINA),
        );
        rig.replicate();
        (rig, Disk::new(PEARL, &[MINA]))
    }

    // ── A-2 · a co-operator's invite joins with the creator away ───────────────────────────

    #[tokio::test]
    async fn coop_invite_joins_without_creator() {
        in_time(async {
            let (rig, pearl_disk) = with_pearl();
            let mina = boot(&rig.mina).await;
            let joon = boot(&rig.joon).await;
            let pearl = boot(&pearl_disk).await;
            introduce(&[&mina, &joon, &pearl]).await;
            start_all(&[&mina]).await;

            // The creator is away, and Mina's probes of it fail until its sync half reads it as
            // not reachable from here: the band is the surface's, the judgment stays the
            // record's.
            for _ in 0..4 {
                mina.clock.advance(Duration::from_secs(61));
                pass(&mina, &[&mina]).await;
            }
            let band = mina
                .host
                .read_room(&rig.room, |store| {
                    rustain::adapters::shared_room::standing(
                        store.projected(),
                        &mina.id,
                        mina.sync.presence(),
                        rustain::domain::clock::Clock::now(&*mina.clock),
                    )
                })
                .expect("the room is held");
            assert_eq!(
                band,
                rustain::adapters::shared_room::Standing::Acting,
                "Mina reads the creator as away, so the room shows her acting"
            );

            let invite = mina
                .join
                .offer(&rig.room, &peer_of(PEARL))
                .await
                .expect("a co-operator invites");
            settle(&[&mina, &pearl]).await;
            assert_eq!(pearl.received(&invite), ReceivedState::Open);
            pearl
                .join
                .accept(&invite, "session-pearl", tokens(1_000))
                .await
                .expect("Pearl answers the card");
            settle(&[&pearl, &mina]).await;
            mina.join.tick().await;
            settle(&[&pearl, &mina]).await;

            assert_eq!(pearl.received(&invite), ReceivedState::Joined);
            assert_eq!(mina.members(&rig.room), 4, "Mina confirmed it, alone");
            assert!(is_current(&pearl, &rig.room, PEARL));
            let author = pearl
                .host
                .read_room(&rig.room, |store| {
                    store
                        .set()
                        .iter()
                        .find(|entry| {
                            entry.entry().kind == Kind::Join
                                && entry.entry().author == peer_of(MINA)
                        })
                        .map(|entry| entry.entry().author.clone())
                })
                .expect("the room is held");
            assert_eq!(author, Some(peer_of(MINA)), "the join is Mina's entry");
            mina.stop().await;
            pearl.stop().await;
            joon.stop().await;
        })
        .await;
    }

    // ── A-12 · an archive voids the open invite on both ends ───────────────────────────────

    #[tokio::test]
    async fn archive_voids_invite() {
        in_time(async {
            let (rig, pearl_disk) = with_pearl();
            let kira = boot(&rig.kira).await;
            let mina = boot(&rig.mina).await;
            let pearl = boot(&pearl_disk).await;
            introduce(&[&kira, &mina, &pearl]).await;
            start_all(&[&kira, &mina]).await;
            quiesce(&[&kira, &mina]).await;
            let invite = mina
                .join
                .offer(&rig.room, &peer_of(PEARL))
                .await
                .expect("a co-operator invites");
            settle(&[&mina, &pearl, &kira]).await;
            assert_eq!(pearl.received(&invite), ReceivedState::Open);

            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::LeaveForGood { successor: None },
                )
                .expect("the creator archives the room");
            quiesce(&[&kira, &mina]).await;
            mina.join.tick().await;
            settle(&[&mina, &pearl, &kira]).await;
            assert_eq!(
                mina.sent(&rig.room, &invite),
                SentState::Voided(InviteVoid::Archived)
            );
            assert_eq!(
                pearl.received(&invite),
                ReceivedState::Voided(InviteVoid::Archived)
            );

            // A late answer joins nothing.
            let late = pearl
                .join
                .accept(&invite, "session-pearl", tokens(1_000))
                .await;
            settle(&[&pearl, &mina, &kira]).await;
            assert!(late.is_err() || pearl.received(&invite) != ReceivedState::Joined);
            assert!(pearl.host.read_room(&rig.room, |_| ()).is_err());
            assert_eq!(mina.members(&rig.room), 3);
            // The copies are read-only: nobody posts or invites.
            for host in [&kira, &mina] {
                let session = if host.id == kira.id {
                    "session-kira"
                } else {
                    "session-mina"
                };
                assert!(
                    host.host
                        .apply(
                            &lease(),
                            session,
                            RoomAction::Post {
                                text: "late".to_owned(),
                                names: Vec::new(),
                                reply_to: None,
                            }
                        )
                        .is_err()
                );
                assert!(host.join.offer(&rig.room, &peer_of(PEARL)).await.is_err());
            }
            kira.stop().await;
            mina.stop().await;
            pearl.stop().await;
        })
        .await;
    }

    #[test]
    fn the_profile_the_rooms_are_created_in_is_the_one_that_has_co_operators() {
        assert_eq!(Profile::HIGHEST_VERSION, 8);
        let profile = Profile::for_genesis(Profile::HIGHEST_VERSION).expect("version 8");
        assert!(profile.has(Kind::CoopAppoint) && profile.has(Kind::Archive));
        let _ = (
            fold as fn(&VerifiedSet, Profile) -> Projection,
            Role::Member,
        );
    }
}

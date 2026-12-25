//! Tests of the join half: inviting, accepting, waiting, confirming and refusing (AD-2803,
//! AD-2804). Each host is a real room host over its own data directory with a real invite book
//! and join half; the network between them is an in-process transport that delivers a frame
//! through the receiver's admission and handler, and can take a host down, lose one frame, or
//! count what was sent. Clocks are injected: the monotonic clock that judges deadlines, and the
//! clock the backoff reads.

use std::path::Path;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde_json::Value;

use super::super::admission::RoomAuthority;
use super::super::link::{RoomOps, RoomRoute, RoomTransport, StoreOps, StoreRoutes, Switch};
use super::super::object::Hash32;
use super::super::tests::{Scene, signer, tokens};
use super::super::view::ViewAudience;
use super::super::wire::{VerifiedHop, decode_link};
use super::super::{
    InviteDecline, InviteRefusal, MAX_RECEIVED, MAX_RECEIVED_PER_PEER, RoomAction, bound_room,
};
use super::*;
use crate::domain::clock::MockClock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AgentEnvelope, AppConfig, FrameVerdict, PathObservation};
use crate::domain::ports::PeerTransportError;
use crate::domain::services::pairing::Hex;

const RELAY: &str = "https://relay.example";
const WAIT: Duration = Duration::from_secs(5);

fn peer(who: &AgentSigner) -> PeerId {
    who.identity().peer_id.clone()
}

fn op_name(op: &RoomOp) -> &'static str {
    match op {
        RoomOp::Invite(_) => "invite",
        RoomOp::InviteVoid { .. } => "void",
        RoomOp::Answer { .. } => "answer",
        RoomOp::JoinResult { .. } => "result",
        RoomOp::Heads { .. } => "heads",
        RoomOp::Pull(_) => "pull",
        RoomOp::Entries { .. } => "entries",
        RoomOp::Push { .. } => "push",
    }
}

// ── the network ──────────────────────────────────────────────────────────────────────────────

type Hosted = (Arc<RoomHost>, Arc<StoreOps>);

/// Delivers each frame through the receiver's admission and handler, as its ingress would.
#[derive(Default)]
struct Net {
    nodes: Mutex<HashMap<PeerId, Hosted>>,
    down: Mutex<HashSet<PeerId>>,
    drops: Mutex<Vec<(PeerId, &'static str)>>,
    frames: Mutex<Vec<(PeerId, &'static str)>>,
}

impl Net {
    fn take_down(&self, who: &PeerId) {
        self.down.lock().insert(who.clone());
    }

    fn bring_up(&self, who: &PeerId) {
        self.down.lock().remove(who);
    }

    /// The next `op` frame sent to `to` is lost on the way.
    fn lose_next(&self, to: &PeerId, op: &'static str) {
        self.drops.lock().push((to.clone(), op));
    }

    /// Frames of `op` that were sent to `to`, delivered or not.
    fn count(&self, to: &PeerId, op: &str) -> usize {
        self.frames
            .lock()
            .iter()
            .filter(|(peer, name)| peer == to && *name == op)
            .count()
    }
}

#[async_trait]
impl RoomTransport for Net {
    async fn send_room(
        &self,
        route: &RoomRoute,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let to = route.peer().clone();
        let hop = VerifiedHop::new(envelope);
        let request = decode_link(&hop, &to).map_err(|_| PeerTransportError::Closed)?;
        let name = op_name(&request.op);
        self.frames.lock().push((to.clone(), name));
        if self.down.lock().contains(&to) {
            return Err(PeerTransportError::Closed);
        }
        {
            let mut drops = self.drops.lock();
            if let Some(at) = drops.iter().position(|(who, op)| *who == to && *op == name) {
                drops.remove(at);
                return Err(PeerTransportError::Closed);
            }
        }
        let hosted = self.nodes.lock().get(&to).cloned();
        let Some((host, ops)) = hosted else {
            return Err(PeerTransportError::Closed);
        };
        let reply = match host.authorize(&hop, &request) {
            Ok(permit) => ops.handle(permit, request).await,
            Err(refusal) => RoomReply::Refused(refusal),
        };
        Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(reply.to_answer()))
    }
}

/// The monotonic clock of one host, with its boot.
struct MockMono(Mutex<ClockReading>);

impl MockMono {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockReading {
            boot: Hex([7; 16]),
            nanos: 5_000_000_000,
        })))
    }

    fn advance(&self, by: Duration) {
        let nanos = u64::try_from(by.as_nanos()).expect("a short duration");
        self.0.lock().nanos += nanos;
    }

    fn reboot(&self) {
        *self.0.lock() = ClockReading {
            boot: Hex([9; 16]),
            nanos: 1_000,
        };
    }
}

impl Monotonic for MockMono {
    fn reading(&self) -> ClockReading {
        *self.0.lock()
    }
}

/// The pairings of one host.
#[derive(Default)]
struct Pairs(Mutex<HashMap<PeerId, [u8; 32]>>);

impl Pairs {
    fn pair(&self, who: &AgentSigner) {
        let key = who.identity().public_key.clone().try_into().expect("a key");
        self.0.lock().insert(peer(who), key);
    }

    fn revoke(&self, who: &AgentSigner) {
        self.0.lock().remove(&peer(who));
    }
}

impl super::super::PairedRoutes for Pairs {
    fn paired_relay(&self, peer: &PeerId) -> Option<String> {
        self.0.lock().contains_key(peer).then(|| RELAY.to_owned())
    }
}

impl PairedKeys for Pairs {
    fn paired(&self, peer: &PeerId) -> Option<PairedGrant> {
        self.0.lock().get(peer).map(|key| PairedGrant {
            key: *key,
            relay: Some(RELAY.to_owned()),
        })
    }
}

// ── one host ─────────────────────────────────────────────────────────────────────────────────

struct Node {
    signer: AgentSigner,
    peer: PeerId,
    data: tempfile::TempDir,
    live: Arc<ArcSwap<AppConfig>>,
    clock: Arc<MockClock>,
    mono: Arc<MockMono>,
    pairs: Arc<Pairs>,
    net: Arc<Net>,
    host: Arc<RoomHost>,
    book: Arc<InviteBook>,
    join: Arc<RoomJoin>,
    ops: Arc<StoreOps>,
}

fn config(enabled: bool) -> Arc<ArcSwap<AppConfig>> {
    let mut config = AppConfig::default();
    config.rooms.enabled = enabled;
    Arc::new(ArcSwap::from_pointee(config))
}

impl Node {
    fn new(net: &Arc<Net>, seed: u8) -> Self {
        let signer = signer(seed);
        let live = config(true);
        let clock = Arc::new(MockClock::at_wall_ms(1_000_000));
        let mono = MockMono::new();
        let pairs = Arc::new(Pairs::default());
        let data = tempfile::tempdir().expect("temp dir");
        store_identity(data.path(), seed);
        let (host, book, join, ops) =
            assemble(net, &signer, data.path(), &live, &clock, &mono, &pairs);
        Self {
            peer: peer(&signer),
            signer,
            data,
            live,
            clock,
            mono,
            pairs,
            net: Arc::clone(net),
            host,
            book,
            join,
            ops,
        }
    }

    /// A restart: every in-memory thing is new, the files are the same.
    fn restart(&mut self) {
        let (host, book, join, ops) = assemble(
            &self.net,
            &self.signer,
            self.data.path(),
            &self.live,
            &self.clock,
            &self.mono,
            &self.pairs,
        );
        self.host = host;
        self.book = book;
        self.join = join;
        self.ops = ops;
    }

    fn set_enabled(&self, on: bool) {
        let mut next = AppConfig::default();
        next.rooms.enabled = on;
        self.live.store(Arc::new(next));
    }

    /// This host has a room of its own and is its creator.
    fn create(&self, scene: &Scene, session: &str) {
        RoomStore::create(self.data.path(), session, &scene.genesis).expect("room is created");
    }

    fn members(&self, room: &RoomId) -> Vec<PeerId> {
        self.host
            .read_room(room, |store| {
                store
                    .projected()
                    .members()
                    .iter()
                    .filter(|member| member.state == MemberState::Current)
                    .map(|member| member.peer.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn entries(&self, room: &RoomId, kind: Kind) -> Vec<VerifiedEntry> {
        self.host
            .read_room(room, |store| {
                store
                    .set()
                    .iter()
                    .filter(|entry| entry.entry().kind == kind)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn digest(&self, room: &RoomId) -> Hash32 {
        self.host
            .read_room(room, |store| store.projected().terms().0.digest())
            .expect("room is held")
    }

    fn received_state(&self, invite: &EntryHash) -> ReceivedState {
        self.book
            .received()
            .into_iter()
            .find(|held| held.hash == *invite)
            .expect("the invite is held")
            .state
    }

    fn sent_state(&self, room: &RoomId, invite: &EntryHash) -> SentState {
        self.book
            .sent(room)
            .into_iter()
            .find(|held| held.hash == *invite)
            .expect("the invite was sent")
            .state
    }

    /// The files of the host's rooms area.
    fn files(&self) -> Vec<String> {
        let mut found = Vec::new();
        walk(self.data.path(), self.data.path(), &mut found);
        found.sort();
        found
    }

    async fn offer(&self, room: &RoomId, to: &Node) -> EntryHash {
        self.join
            .offer(room, &to.peer)
            .await
            .expect("the invite is offered")
    }
}

/// The host's identity key in its data directory, where a writer's action reads it from.
fn store_identity(data: &Path, seed: u8) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
    for item in std::fs::read_dir(dir).expect("directory lists") {
        let item = item.expect("entry reads");
        let name = item
            .path()
            .strip_prefix(root)
            .expect("under the root")
            .display()
            .to_string();
        if item.metadata().expect("metadata reads").is_dir() {
            walk(&item.path(), root, out);
        } else {
            out.push(name);
        }
    }
}

fn assemble(
    net: &Arc<Net>,
    signer: &AgentSigner,
    data: &Path,
    live: &Arc<ArcSwap<AppConfig>>,
    clock: &Arc<MockClock>,
    mono: &Arc<MockMono>,
    pairs: &Arc<Pairs>,
) -> (Arc<RoomHost>, Arc<InviteBook>, Arc<RoomJoin>, Arc<StoreOps>) {
    let host = Arc::new(RoomHost::new(
        data.to_path_buf(),
        Arc::clone(live),
        clock.clone(),
        Arc::new(|_| true),
    ));
    let book = Arc::new(InviteBook::open(data).expect("the book opens"));
    let switch: Switch = {
        let live = Arc::clone(live);
        Arc::new(move || live.load().rooms.enabled)
    };
    let routes = StoreRoutes::new(Arc::clone(&host), pairs.clone()).with_book(Arc::clone(&book));
    let link = Arc::new(RoomLink::new(
        signer.clone(),
        net.clone(),
        Arc::new(routes),
        switch,
        clock.clone(),
        WAIT,
    ));
    let join = RoomJoin::new(
        Arc::clone(&host),
        Arc::clone(&link),
        Arc::clone(&book),
        signer.clone(),
        pairs.clone(),
        mono.clone(),
        clock.clone(),
    );
    let ops = Arc::new(StoreOps::new(Arc::clone(&host), link).with_join(Arc::clone(&join)));
    net.nodes
        .lock()
        .insert(peer(signer), (Arc::clone(&host), Arc::clone(&ops)));
    (host, book, join, ops)
}

/// Run every background send of every host until none is left.
async fn settle(nodes: &[&Node]) {
    for _ in 0..6 {
        for node in nodes {
            node.join.settled().await;
            node.ops.settled().await;
        }
    }
}

/// Mina (2) and Kira (1) paired with each other; Kira holds a room and is its creator.
fn kira_and_mina() -> (Arc<Net>, Node, Node, Scene, RoomId) {
    let net = Arc::new(Net::default());
    let kira = Node::new(&net, 1);
    let mina = Node::new(&net, 2);
    let scene = Scene::new();
    kira.create(&scene, "session-kira");
    kira.pairs.pair(&mina.signer);
    mina.pairs.pair(&kira.signer);
    let room = scene.room();
    (net, kira, mina, scene, room)
}

/// Kira invites Mina, Mina accepts, and every send is run to its end.
async fn joined(kira: &Node, mina: &Node, room: &RoomId) -> EntryHash {
    let invite = kira.offer(room, mina).await;
    settle(&[kira, mina]).await;
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[kira, mina]).await;
    invite
}

fn descriptor(limit: Budget) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: "agent".to_owned(),
        domain: "general".to_owned(),
        operator_label: "operator".to_owned(),
        home_relay: None,
        own_limit: limit,
        supported_versions: vec![1],
    }
}

fn acceptance_of(
    who: &AgentSigner,
    invite: &EntryHash,
    digest: Hash32,
    limit: Budget,
) -> SignedAcceptance {
    sign_acceptance(
        who,
        1,
        UnsignedAcceptance {
            invite: *invite,
            terms_digest: digest,
            descriptor: descriptor(limit),
        },
    )
    .expect("acceptance signs")
}

/// What `from` would send Kira's host for `invite`, handed to its handler as admission would
/// after judging it.
async fn answer_to(
    kira: &Node,
    from: &AgentSigner,
    room: RoomId,
    invite: EntryHash,
    acceptance: &SignedAcceptance,
) -> RoomReply {
    let statement =
        ObjectBytes::statement(acceptance_bytes(acceptance).expect("encodes")).expect("bounded");
    let request = RoomRequest {
        version: 1,
        room,
        to: kira.peer.clone(),
        op: RoomOp::Answer {
            invite,
            answer: Answer::Accept(statement),
        },
    };
    let permit = RoomPermit {
        room,
        peer: peer(from),
        scope: PermitScope::Bootstrap(invite),
    };
    kira.ops.handle(permit, request).await
}

// ── accept and confirm ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn accepting_makes_a_member_on_both_hosts_and_pulls_the_proof() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;

    let card = mina.book.received().remove(0);
    assert_eq!(card.hash, invite);
    assert_eq!(card.state, ReceivedState::Open);
    assert_eq!(card.from, kira.peer);
    assert_eq!(card.terms.name, "Docs room");
    assert_eq!(card.inviter.agent_name, "kira-agent");
    assert!(
        mina.files().iter().all(|file| !file.contains("feeds")),
        "an open card is no room: {:?}",
        mina.files()
    );

    let state = mina
        .join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    assert_eq!(state, ReceivedState::Waiting);
    settle(&[&kira, &mina]).await;

    let both = vec![kira.peer.clone(), mina.peer.clone()];
    assert_eq!(kira.members(&room), both);
    assert_eq!(mina.members(&room), both);
    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
    let SentState::Joined { join } = kira.sent_state(&room, &invite) else {
        panic!("the inviter's book shows the join");
    };
    assert_eq!(kira.entries(&room, Kind::Join).len(), 1);
    assert_eq!(kira.entries(&room, Kind::Join)[0].hash(), join);
    assert_eq!(
        bound_room(mina.data.path(), "session-mina").expect("scans"),
        Some(room),
        "the accepting session is the room's"
    );
    mina.host
        .view_for("session-mina", ViewAudience::Writer)
        .expect("the member sees the room");
    assert_eq!(
        mina.entries(&room, Kind::Genesis).len(),
        1,
        "the creator's feed came by the proof pull"
    );
    assert_eq!(net.count(&kira.peer, "pull"), 1);
    assert!(net.count(&mina.peer, "entries") >= 1);
}

#[tokio::test]
async fn an_inviter_offline_during_accept_leaves_the_invitee_waiting_with_no_record_access() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    let kept = kira.entries(&room, Kind::Invite).len();
    net.take_down(&kira.peer);

    let state = mina
        .join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    assert_eq!(state, ReceivedState::Waiting);
    assert_eq!(mina.received_state(&invite), ReceivedState::Waiting);
    assert!(
        mina.host.read_room(&room, |_| ()).is_err(),
        "no copy of the room"
    );
    assert!(
        mina.host
            .view_for("session-mina", ViewAudience::Writer)
            .is_err()
    );
    assert_eq!(
        bound_room(mina.data.path(), "session-mina").expect("scans"),
        None
    );
    assert!(
        mina.files().iter().all(|file| !file.contains("feeds")),
        "{:?}",
        mina.files()
    );
    assert_eq!(kira.entries(&room, Kind::Invite).len(), kept);
    assert!(kira.entries(&room, Kind::Join).is_empty());

    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
    assert_eq!(mina.members(&room).len(), 2);
    assert_eq!(kira.entries(&room, Kind::Join).len(), 1);
}

#[tokio::test]
async fn the_answer_is_retried_on_the_backoff_and_not_before() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;
    let attempts = || net.count(&kira.peer, "answer");
    assert_eq!(attempts(), 1);

    let step = async |by: Duration| {
        mina.clock.advance(by);
        mina.join.tick().await;
        settle(&[&kira, &mina]).await;
    };
    step(Duration::from_millis(500)).await;
    assert_eq!(attempts(), 1, "not due before the first second");
    step(Duration::from_millis(500)).await;
    assert_eq!(attempts(), 2, "due after 1 s");
    step(Duration::from_secs(1)).await;
    assert_eq!(attempts(), 2, "the next wait is 2 s");
    step(Duration::from_secs(1)).await;
    assert_eq!(attempts(), 3);
    assert_eq!(mina.received_state(&invite), ReceivedState::Waiting);
}

#[tokio::test]
async fn two_answers_for_the_last_place_give_one_join_and_a_named_refusal() {
    let net = Arc::new(Net::default());
    let kira = Node::new(&net, 1);
    let mut scene = Scene::new();
    kira.create(&scene, "session-kira");
    let room = scene.room();
    let mut store = RoomStore::open_verified(kira.data.path(), &room).expect("room opens");
    for seed in 10..24 {
        let (invite, join) = scene.admit(&signer(seed), "Member");
        store.ingest(invite).expect("invite stored");
        store.ingest(join).expect("join stored");
    }
    assert_eq!(kira.members(&room).len(), 15);
    let (first, second, third) = (
        Node::new(&net, 60),
        Node::new(&net, 61),
        Node::new(&net, 62),
    );
    for node in [&first, &second, &third] {
        kira.pairs.pair(&node.signer);
        node.pairs.pair(&kira.signer);
    }
    let invite_first = kira.offer(&room, &first).await;
    let invite_second = kira.offer(&room, &second).await;
    settle(&[&kira, &first, &second]).await;

    let (a, b) = tokio::join!(
        first.join.accept(&invite_first, "session-a", tokens(1_000)),
        second
            .join
            .accept(&invite_second, "session-b", tokens(1_000)),
    );
    a.expect("accepted");
    b.expect("accepted");
    settle(&[&kira, &first, &second]).await;

    let states = [
        first.received_state(&invite_first),
        second.received_state(&invite_second),
    ];
    let joined = states
        .iter()
        .filter(|state| **state == ReceivedState::Joined)
        .count();
    let full = states
        .iter()
        .filter(|state| **state == ReceivedState::Refused(InviteRefusal::RoomFull))
        .count();
    assert_eq!((joined, full), (1, 1), "{states:?}");
    assert_eq!(kira.members(&room).len(), 16, "the room holds sixteen");
    assert_eq!(
        [&first, &second]
            .iter()
            .filter(|node| bound_room(node.data.path(), "session-a")
                .expect("scans")
                .is_some()
                || bound_room(node.data.path(), "session-b")
                    .expect("scans")
                    .is_some())
            .count(),
        1,
        "only the one that joined holds a room"
    );
    let projection = kira
        .host
        .read_room(&room, |store| store.projection())
        .expect("room is held");
    assert_eq!(projection.refusals().len(), 1);
    assert_eq!(
        projection.refusals()[0].reason,
        RefusalReason::RoomFull,
        "the refusal is signed into the record"
    );
    // The seventeenth: no place may be free.
    let refused = kira.join.offer(&room, &third.peer).await;
    assert_eq!(refused, Err(RoomRefusal::RoomFull));
}

// ── time and terms ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_answer_that_waits_past_the_deadline_is_refused_as_expired() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    kira.mono.advance(Deadline::LIFE);
    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(
        mina.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::Expired)
    );
    assert!(kira.entries(&room, Kind::Join).is_empty());
    assert_eq!(kira.sent_state(&room, &invite), SentState::Expired);
    let refused = kira.entries(&room, Kind::Refused);
    assert_eq!(refused.len(), 1, "the refusal is signed into the record");
    assert!(mina.host.read_room(&room, |_| ()).is_err(), "no room here");
}

#[tokio::test]
async fn an_answer_just_inside_the_deadline_still_joins() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    kira.mono.advance(Deadline::LIFE - Duration::from_secs(1));
    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
}

#[tokio::test]
async fn a_reboot_expires_an_invite_and_the_wall_clock_never_extends_it() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    // The inviter's host rebooted: its deadline's boot is gone. Its wall clock still says the
    // invite is minutes old.
    kira.mono.reboot();
    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(
        mina.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::Expired)
    );
    assert!(kira.entries(&room, Kind::Join).is_empty());
}

#[tokio::test]
async fn a_deadline_reached_with_no_answer_expires_the_invite_on_the_inviters_tick() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    assert_eq!(kira.sent_state(&room, &invite), SentState::Offered);

    kira.mono.advance(Deadline::LIFE);
    kira.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(kira.sent_state(&room, &invite), SentState::Expired);
}

#[tokio::test]
async fn an_answer_to_terms_that_changed_while_it_travelled_is_refused() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    kira.host
        .apply(
            &WriterLease::authenticated(1),
            "session-kira",
            RoomAction::Terms {
                topic: "ship the changelog".to_owned(),
                budget: tokens(100_000),
            },
        )
        .expect("the creator changes the topic");
    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(
        mina.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::TermsChanged),
        "the old answer is refused"
    );
    assert!(kira.entries(&room, Kind::Join).is_empty());
    assert_eq!(kira.members(&room).len(), 1);
}

#[tokio::test]
async fn a_change_of_terms_voids_open_invites_on_both_ends_and_a_roster_change_does_not() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let joon = Node::new(&net, 3);
    kira.pairs.pair(&joon.signer);
    joon.pairs.pair(&kira.signer);
    let for_mina = kira.offer(&room, &mina).await;
    let for_joon = kira.offer(&room, &joon).await;
    settle(&[&kira, &mina, &joon]).await;

    // Joon joins: the roster changes, the terms do not.
    joon.join
        .accept(&for_joon, "session-joon", tokens(2_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina, &joon]).await;
    kira.join.tick().await;
    settle(&[&kira, &mina, &joon]).await;
    assert_eq!(mina.received_state(&for_mina), ReceivedState::Open);
    assert_eq!(kira.sent_state(&room, &for_mina), SentState::Offered);

    // A budget change moves the terms.
    kira.host
        .apply(
            &WriterLease::authenticated(1),
            "session-kira",
            RoomAction::Terms {
                topic: "ship the docs".to_owned(),
                budget: tokens(200_000),
            },
        )
        .expect("the creator changes the budget");
    kira.join.tick().await;
    settle(&[&kira, &mina, &joon]).await;

    assert_eq!(
        kira.sent_state(&room, &for_mina),
        SentState::Voided(InviteVoid::TermsChanged)
    );
    assert_eq!(
        mina.received_state(&for_mina),
        ReceivedState::Voided(InviteVoid::TermsChanged),
        "the invitee's card is voided too"
    );
    assert_eq!(
        mina.join
            .accept(&for_mina, "session-mina", tokens(1_000))
            .await,
        Err(RoomRefusal::InviteNotOpen)
    );
    // Joon had joined before the change: it stays.
    assert_eq!(joon.received_state(&for_joon), ReceivedState::Joined);
}

// ── lost frames, repeats and restarts ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_lost_reply_and_a_repeated_answer_give_the_same_join() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.lose_next(&mina.peer, "result");

    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;
    assert_eq!(mina.received_state(&invite), ReceivedState::Waiting);
    let join = kira.entries(&room, Kind::Join);
    assert_eq!(join.len(), 1, "the inviter completed the join");

    // The invitee asks again, as it does when the confirmation does not come.
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(net.count(&kira.peer, "answer"), 2);
    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
    assert_eq!(
        kira.entries(&room, Kind::Join),
        join,
        "one join, the same one"
    );
    assert_eq!(mina.members(&room).len(), 2);
}

#[tokio::test]
async fn a_crash_after_the_acceptance_is_persisted_resumes_to_the_same_acceptance() {
    let (net, kira, mut mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;
    let before = mina
        .book
        .received_one(&invite)
        .expect("reads")
        .expect("held")
        .answer;

    mina.restart();
    net.bring_up(&kira.peer);
    assert_eq!(mina.received_state(&invite), ReceivedState::Waiting);
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    let after = mina
        .book
        .received_one(&invite)
        .expect("reads")
        .expect("held")
        .answer;
    assert_eq!(before, after, "the persisted acceptance is the one sent");
    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
    let join = &kira.entries(&room, Kind::Join)[0];
    let wrapped = JoinBody::from_verified(&join.entry().body).expect("a join body");
    let Some(StoredAnswer::Accept(statement)) = after else {
        panic!("an acceptance was kept");
    };
    assert_eq!(
        b64(&acceptance_bytes(&wrapped.acceptance).expect("encodes")),
        statement
    );
}

#[tokio::test]
async fn a_crash_after_the_join_and_before_the_books_resumes_to_the_same_join() {
    let (_net, kira, mut mina, _scene, room) = kira_and_mina();
    let invite = joined(&kira, &mina, &room).await;
    let join = kira.entries(&room, Kind::Join);
    let stores = mina.entries(&room, Kind::Chat).len();

    // As if both hosts crashed after writing the record and before writing their books.
    kira.book
        .change_sent(&invite, |held| held.state = SentState::Offered)
        .expect("book changes");
    mina.book
        .change_received(&invite, |held| {
            held.state = ReceivedState::Waiting;
            held.answered = false;
        })
        .expect("book changes");
    mina.restart();
    let mut kira = kira;
    kira.restart();

    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert_eq!(kira.entries(&room, Kind::Join), join, "no second join");
    assert_eq!(mina.received_state(&invite), ReceivedState::Joined);
    assert!(matches!(
        kira.sent_state(&room, &invite),
        SentState::Joined { .. }
    ));
    assert_eq!(mina.entries(&room, Kind::Chat).len(), stores);
    assert_eq!(mina.members(&room).len(), 2);
}

#[tokio::test]
async fn a_page_of_history_that_answers_a_pull_is_stored() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    joined(&kira, &mina, &room).await;
    kira.host
        .apply(
            &WriterLease::authenticated(1),
            "session-kira",
            RoomAction::Post {
                text: "after the join".to_owned(),
            },
        )
        .expect("the creator posts");
    assert!(mina.entries(&room, Kind::Chat).is_empty());

    let pull = Pull {
        feeds: vec![FeedWant {
            feed: FeedKey::creator(kira.peer.clone(), &room),
            from_seq: 0,
        }],
        hashes: Vec::new(),
        max_objects: 64,
        max_bytes: 512 * 1024,
    };
    mina.join
        .send(&room, 1, &kira.peer, RoomOp::Pull(pull))
        .await
        .expect("the pull is sent");
    settle(&[&kira, &mina]).await;

    assert_eq!(
        mina.entries(&room, Kind::Chat).len(),
        1,
        "the page was stored"
    );
}

#[tokio::test]
async fn an_offer_made_twice_for_one_peer_is_one_invite() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    let first = kira.offer(&room, &mina).await;
    let again = kira.offer(&room, &mina).await;
    assert_eq!(first, again);
    assert_eq!(kira.entries(&room, Kind::Invite).len(), 1);
    assert_eq!(kira.book.sent(&room).len(), 1);
}

// ── who may do what ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_offer_needs_a_creator_a_pairing_and_a_non_member() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let stranger = Node::new(&net, 9);
    assert_eq!(
        kira.join.offer(&room, &stranger.peer).await,
        Err(RoomRefusal::NotPaired)
    );
    assert_eq!(
        mina.join.offer(&room, &kira.peer).await,
        Err(RoomRefusal::NotInRoom),
        "a host that holds no copy of the room cannot invite into it"
    );
    joined(&kira, &mina, &room).await;
    assert_eq!(
        kira.join.offer(&room, &mina.peer).await,
        Err(RoomRefusal::AlreadyMember)
    );
    assert_eq!(
        mina.join.offer(&room, &stranger.peer).await,
        Err(RoomRefusal::NotPaired)
    );
    mina.pairs.pair(&stranger.signer);
    assert_eq!(
        mina.join.offer(&room, &stranger.peer).await,
        Err(RoomRefusal::NotCreator),
        "only the creator invites in this version"
    );
    kira.set_enabled(false);
    assert_eq!(
        kira.join.offer(&room, &stranger.peer).await,
        Err(RoomRefusal::RoomsOff)
    );
}

#[tokio::test]
async fn an_acceptance_of_another_peer_room_invite_or_limit_is_refused() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let joon = Node::new(&net, 3);
    kira.pairs.pair(&joon.signer);
    let for_mina = kira.offer(&room, &mina).await;
    let for_joon = kira.offer(&room, &joon).await;
    let digest = kira.digest(&room);
    let refused = RoomReply::Refused(LinkRefusal::NotAuthorized);

    // Joon's acceptance, sent by Mina.
    let others = acceptance_of(&joon.signer, &for_mina, digest, tokens(1_000));
    assert_eq!(
        answer_to(&kira, &mina.signer, room, for_mina, &others).await,
        refused
    );
    // Mina's acceptance of Joon's invite.
    let wrong_invite = acceptance_of(&mina.signer, &for_joon, digest, tokens(1_000));
    assert_eq!(
        answer_to(&kira, &mina.signer, room, for_mina, &wrong_invite).await,
        refused
    );
    // Another room: Kira's host holds no invite of this name there.
    let elsewhere = RoomId::from_hash(Hash32::of(b"another room"));
    let right = acceptance_of(&mina.signer, &for_mina, digest, tokens(1_000));
    assert_eq!(
        answer_to(&kira, &mina.signer, elsewhere, for_mina, &right).await,
        RoomReply::Refused(LinkRefusal::NotMember)
    );
    assert!(kira.entries(&room, Kind::Join).is_empty(), "nothing joined");

    // The right one joins; a second acceptance with another limit does not change it.
    assert_eq!(
        answer_to(&kira, &mina.signer, room, for_mina, &right).await,
        RoomReply::Accepted
    );
    kira.join.settled().await;
    assert_eq!(kira.entries(&room, Kind::Join).len(), 1);
    let other_limit = acceptance_of(&mina.signer, &for_mina, digest, tokens(9_999));
    assert_eq!(
        answer_to(&kira, &mina.signer, room, for_mina, &other_limit).await,
        refused
    );
    assert_eq!(kira.entries(&room, Kind::Join).len(), 1);
    // The same acceptance again is the same join.
    assert_eq!(
        answer_to(&kira, &mina.signer, room, for_mina, &right).await,
        RoomReply::Accepted
    );
    kira.join.settled().await;
    assert_eq!(kira.entries(&room, Kind::Join).len(), 1);
}

#[tokio::test]
async fn a_revoked_pairing_cannot_answer() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;

    kira.pairs.revoke(&mina.signer);
    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.join.tick().await;
    settle(&[&kira, &mina]).await;

    assert!(kira.entries(&room, Kind::Join).is_empty());
    assert_eq!(mina.received_state(&invite), ReceivedState::Waiting);
    assert_eq!(kira.members(&room).len(), 1);
}

#[tokio::test]
async fn a_host_with_rooms_off_stores_nothing_and_the_inviter_reads_that_rooms_are_off() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    mina.set_enabled(false);
    let before = mina.files();

    let offered = kira.join.offer(&room, &mina.peer).await;

    assert_eq!(offered, Err(RoomRefusal::PeerRoomsOff));
    assert_eq!(mina.files(), before, "no file, no trace");
    assert!(mina.book.received().is_empty(), "no card");
    let sent = kira.book.sent(&room);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].state, SentState::RoomsOff);
    // Turned on, a new invite is delivered.
    mina.set_enabled(true);
    let invite = kira.offer(&room, &mina).await;
    assert_eq!(mina.received_state(&invite), ReceivedState::Open);
}

#[tokio::test]
async fn turning_rooms_off_stops_every_join_frame_and_answer() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    mina.set_enabled(false);

    assert_eq!(
        mina.join
            .accept(&invite, "session-mina", tokens(5_000))
            .await,
        Err(RoomRefusal::RoomsOff)
    );
    assert_eq!(
        mina.join.decline(&invite, DeclineReason::Declined).await,
        Err(RoomRefusal::RoomsOff)
    );
    assert_eq!(mina.received_state(&invite), ReceivedState::Open);
}

#[tokio::test]
async fn declining_ends_the_card_and_the_inviter_is_told() {
    let (_net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;

    mina.join
        .decline(&invite, DeclineReason::Declined)
        .await
        .expect("declined");
    settle(&[&kira, &mina]).await;

    assert_eq!(mina.received_state(&invite), ReceivedState::Declined);
    assert_eq!(
        kira.sent_state(&room, &invite),
        SentState::Declined(InviteDecline::Declined)
    );
    assert_eq!(
        mina.join
            .accept(&invite, "session-mina", tokens(5_000))
            .await,
        Err(RoomRefusal::InviteNotOpen)
    );
    assert!(mina.host.read_room(&room, |_| ()).is_err());
}

#[tokio::test]
async fn accept_refuses_a_bad_limit_an_unknown_invite_and_a_session_that_is_taken() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let invite = kira.offer(&room, &mina).await;
    settle(&[&kira, &mina]).await;
    let none = Budget {
        tokens: None,
        cost_micros: None,
    };
    let zero = Budget {
        tokens: Some(0),
        cost_micros: None,
    };
    assert_eq!(
        mina.join.accept(&invite, "session-mina", none).await,
        Err(RoomRefusal::OwnLimitNoDimension)
    );
    assert_eq!(
        mina.join.accept(&invite, "session-mina", zero).await,
        Err(RoomRefusal::OwnLimitZero)
    );
    let unknown = EntryHash::from_hash(Hash32::of(b"no such invite"));
    assert_eq!(
        mina.join.accept(&unknown, "session-mina", tokens(1)).await,
        Err(RoomRefusal::UnknownInvite)
    );

    // A waiting session is no longer free to make a room of its own.
    net.take_down(&kira.peer);
    mina.join
        .accept(&invite, "session-mina", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &mina]).await;
    let stored = RoomStore::create(mina.data.path(), "session-mina", &Scene::new().genesis);
    assert!(
        matches!(stored, Err(StoreError::SessionReserved)),
        "a waiting session creates no room: {stored:?}"
    );
}

#[tokio::test]
async fn a_second_invite_cannot_take_a_session_that_is_in_a_room() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    joined(&kira, &mina, &room).await;
    // Another creator, another room, the same invitee.
    let other_creator = Node::new(&net, 5);
    let other = {
        let mut scene = Scene::new();
        let genesis = super::super::tests::genesis(&other_creator.signer, 77);
        scene.genesis = genesis;
        scene
    };
    other_creator.create(&other, "session-five");
    other_creator.pairs.pair(&mina.signer);
    mina.pairs.pair(&other_creator.signer);
    let second = other_creator.offer(&other.room(), &mina).await;
    settle(&[&other_creator, &mina]).await;

    assert_eq!(
        mina.join
            .accept(&second, "session-mina", tokens(1_000))
            .await,
        Err(RoomRefusal::AlreadyInRoom)
    );
}

// ── the invite is verified, and the book is bounded ──────────────────────────────────────────

async fn deliver(
    to: &Node,
    from: &AgentSigner,
    request: RoomRequest,
    invite: EntryHash,
) -> RoomReply {
    let permit = RoomPermit {
        room: request.room,
        peer: peer(from),
        scope: PermitScope::Bootstrap(invite),
    };
    to.ops.handle(permit, request).await
}

#[tokio::test]
async fn an_invite_that_does_not_verify_is_refused_and_leaves_no_trace() {
    let (net, kira, mina, _scene, room) = kira_and_mina();
    let joon = Node::new(&net, 3);
    kira.pairs.pair(&joon.signer);
    let for_mina = kira.offer(&room, &mina).await;
    let for_joon = kira.offer(&room, &joon).await;
    // Frames are built from Kira's own record, then altered.
    let real = |hash: EntryHash| {
        kira.host
            .read_room(&room, |store| invite_request(store, &hash))
            .expect("room is held")
            .expect("the invite is in the record")
    };

    // Changed topic: the terms digest in the signed invite no longer matches.
    let mut request = real(for_mina);
    let RoomOp::Invite(invite) = &mut request.op else {
        panic!("an invite frame");
    };
    invite.terms.topic = "something else".to_owned();
    request.to = mina.peer.clone();
    let reply = deliver(&mina, &kira.signer, request, for_mina).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::Malformed));

    // Joon's invite sent to Mina: it does not name this host.
    let mut request = real(for_joon);
    request.to = mina.peer.clone();
    let reply = deliver(&mina, &kira.signer, request, for_joon).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::NotMember));

    // Not signed by the sender.
    let request = real(for_mina);
    let reply = deliver(&mina, &joon.signer, request, for_mina).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::Malformed));

    assert!(
        mina.book
            .received()
            .iter()
            .all(|held| held.hash != for_joon),
        "an invite for another host is not kept"
    );
}

#[tokio::test]
async fn a_full_invite_book_refuses_the_next_invite_without_dropping_an_open_one() {
    let net = Arc::new(Net::default());
    let kira = Node::new(&net, 1);
    let mina = Node::new(&net, 2);
    kira.pairs.pair(&mina.signer);
    mina.pairs.pair(&kira.signer);
    // Four rooms of one creator, one invite each for Mina.
    let mut rooms = Vec::new();
    for at in 0..=MAX_RECEIVED_PER_PEER {
        let scene = Scene {
            genesis: super::super::tests::genesis(
                &kira.signer,
                100 + u64::try_from(at).expect("small"),
            ),
            ..Scene::new()
        };
        kira.create(&scene, &format!("session-kira-{at}"));
        rooms.push(scene.room());
    }
    let mut invites = Vec::new();
    for room in &rooms[..MAX_RECEIVED_PER_PEER] {
        invites.push(kira.offer(room, &mina).await);
    }
    settle(&[&kira, &mina]).await;
    let open: Vec<EntryHash> = mina.book.received().iter().map(|held| held.hash).collect();
    assert_eq!(open, invites);

    // The next one is refused, and still in the inviter's record and book.
    let fourth = kira.offer(&rooms[MAX_RECEIVED_PER_PEER], &mina).await;
    settle(&[&kira, &mina]).await;
    let kept: Vec<EntryHash> = mina.book.received().iter().map(|held| held.hash).collect();
    assert_eq!(kept, invites, "no open invite was dropped");
    assert_eq!(
        kira.sent_state(&rooms[MAX_RECEIVED_PER_PEER], &fourth),
        SentState::Sending,
        "the inviter keeps it and tries again"
    );

    // Room is made when one card is settled.
    mina.join
        .decline(&invites[0], DeclineReason::Declined)
        .await
        .expect("declined");
    settle(&[&kira, &mina]).await;
    kira.clock.advance(Duration::from_secs(61));
    kira.join.tick().await;
    settle(&[&kira, &mina]).await;
    assert_eq!(
        kira.sent_state(&rooms[MAX_RECEIVED_PER_PEER], &fourth),
        SentState::Offered
    );
    assert_eq!(mina.book.received().len(), MAX_RECEIVED_PER_PEER + 1);
}

fn stored(from: &AgentSigner, at: u8, state: ReceivedState) -> StoredReceived {
    let scene = Scene::new();
    StoredReceived {
        hash: EntryHash::from_hash(Hash32::of(&[at])),
        from: peer(from),
        room: scene.room(),
        version: 1,
        genesis: String::new(),
        invite: String::new(),
        terms: StoredTerms {
            name: "Docs room".to_owned(),
            topic: String::new(),
            budget: tokens(1),
        },
        inviter: descriptor(tokens(1)),
        roster: Vec::new(),
        received_at_ms: u64::from(at),
        state,
        session: None,
        answer: None,
        answered: false,
    }
}

#[test]
fn the_book_keeps_a_bounded_number_and_forgets_only_what_is_settled() {
    let mut file = super::super::invites::BookFile::default();
    for at in 0..u8::try_from(MAX_RECEIVED).expect("small") {
        let from = signer(20 + at);
        file.add_received(stored(&from, at, ReceivedState::Open))
            .expect("room for it");
    }
    let next = stored(&signer(90), 90, ReceivedState::Open);
    assert!(
        matches!(file.add_received(next.clone()), Err(BookError::Full)),
        "every kept invite waits"
    );
    assert_eq!(file.received.len(), MAX_RECEIVED);

    // One is settled: it is the one that goes.
    file.received[3].state = ReceivedState::Declined;
    let gone = file.received[3].hash;
    file.add_received(next).expect("a settled invite made room");
    assert_eq!(file.received.len(), MAX_RECEIVED);
    assert!(file.received.iter().all(|held| held.hash != gone));
    assert!(
        file.received
            .iter()
            .all(|held| held.state != ReceivedState::Declined)
    );
}

#[test]
fn the_book_survives_a_restart_and_a_corrupt_one_is_closed() {
    let data = tempfile::tempdir().expect("temp dir");
    let book = InviteBook::open(data.path()).expect("an empty book opens");
    assert!(book.received().is_empty());
    let held = stored(&signer(2), 1, ReceivedState::Open);
    let hash = held.hash;
    book.update(|file| file.add_received(held).map(|()| ((), true)))
        .expect("stored");

    let again = InviteBook::open(data.path()).expect("reopens");
    assert_eq!(again.received().len(), 1);
    assert_eq!(again.received()[0].hash, hash);

    let path = data.path().join("shared-rooms").join("invites.json");
    std::fs::write(&path, b"{not a book").expect("file is replaced");
    assert!(matches!(
        InviteBook::open(data.path()),
        Err(BookError::Corrupt)
    ));
    assert!(
        again.received().is_empty(),
        "a book that cannot be read lists nothing"
    );
}

#[test]
fn a_deadline_is_a_reading_of_its_own_boot() {
    let now = ClockReading {
        boot: Hex([3; 16]),
        nanos: 10,
    };
    let deadline = Deadline::after(&now).expect("a clock");
    let later = |nanos| ClockReading {
        boot: Hex([3; 16]),
        nanos,
    };
    let limit = 10 + u64::try_from(Deadline::LIFE.as_nanos()).expect("fits");
    assert!(!deadline.expired(&later(limit - 1)));
    assert!(deadline.expired(&later(limit)));
    let other_boot = ClockReading {
        boot: Hex([4; 16]),
        nanos: 11,
    };
    assert!(
        deadline.expired(&other_boot),
        "another boot cannot be compared"
    );
    let clockless = ClockReading {
        boot: Hex([0; 16]),
        nanos: 0,
    };
    assert!(Deadline::after(&clockless).is_none());
}

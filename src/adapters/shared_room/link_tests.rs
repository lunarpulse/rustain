//! Tests of the room link: what a send needs, what it leaves behind, the retry schedule, head
//! coalescing and the two operations this build serves. They drive `RoomLink`, `StoreRoutes`
//! and `StoreOps` over real room stores, with an injected transport, clock and switch.

use arc_swap::ArcSwap;
use std::collections::VecDeque;
use std::path::Path;
use tokio::sync::Notify;

use super::super::object::GenesisBody;
use super::super::profile::Kind;
use super::super::tests::{Chain, Scene, genesis, invite_body, remove_body, signer};
use super::super::wire::{FeedWant, VerifiedHop, VoidReason, decode_link};
use super::*;
use crate::domain::clock::MockClock;
use crate::domain::models::{AppConfig, PathObservation};

fn rooms_config_value(enabled: bool) -> AppConfig {
    let mut config = AppConfig::default();
    config.rooms.enabled = enabled;
    config
}

fn rooms_config(enabled: bool) -> Arc<ArcSwap<AppConfig>> {
    Arc::new(ArcSwap::from_pointee(rooms_config_value(enabled)))
}

const WAIT: Duration = Duration::from_secs(5);
const RELAY: &str = "https://relay.example";
const PAIRED_RELAY: &str = "https://paired.example";

fn peer(who: &AgentSigner) -> PeerId {
    who.identity().peer_id.clone()
}

fn accepted() -> FrameVerdict {
    FrameVerdict::accepted(PathObservation::Direct).with_answer(RoomReply::Accepted.to_answer())
}

fn out_of_step(next_sequence: u64) -> FrameVerdict {
    FrameVerdict::refused(FrameRefusal::FeedPositionMismatch, PathObservation::Direct)
        .with_expected(FeedPosition {
            next_sequence,
            prev_hash: vec![7; 32],
        })
}

enum Step {
    Answer(FrameVerdict),
    /// Answers only after the test releases it.
    Hold(Arc<Notify>, FrameVerdict),
}

struct Sent {
    peer: PeerId,
    relay: String,
    key: [u8; 32],
    envelope: AgentEnvelope<Value>,
}

impl Sent {
    fn sequence(&self) -> u64 {
        self.envelope.header.sequence
    }

    /// The frame as `receiver` would read it.
    fn request(&self, receiver: &PeerId) -> RoomRequest {
        decode_link(&VerifiedHop::new(self.envelope.clone()), receiver).expect("a room frame")
    }
}

/// A transport that records every frame and answers from a script.
#[derive(Default)]
struct FakeTransport {
    sent: Mutex<Vec<Sent>>,
    steps: Mutex<VecDeque<Step>>,
    entered: Notify,
}

impl FakeTransport {
    fn script(&self, step: Step) {
        self.steps.lock().push_back(step);
    }

    fn count(&self) -> usize {
        self.sent.lock().len()
    }

    fn sequences(&self) -> Vec<u64> {
        self.sent.lock().iter().map(Sent::sequence).collect()
    }

    fn request(&self, at: usize, receiver: &PeerId) -> RoomRequest {
        self.sent.lock()[at].request(receiver)
    }
}

#[async_trait]
impl RoomTransport for FakeTransport {
    async fn send_room(
        &self,
        route: &RoomRoute,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        self.sent.lock().push(Sent {
            peer: route.peer().clone(),
            relay: route.relay().to_owned(),
            key: *route.public_key(),
            envelope,
        });
        self.entered.notify_one();
        let step = self.steps.lock().pop_front();
        match step {
            None => Ok(accepted()),
            Some(Step::Answer(verdict)) => Ok(verdict),
            Some(Step::Hold(gate, verdict)) => {
                gate.notified().await;
                Ok(verdict)
            }
        }
    }
}

#[derive(Default)]
struct FakePaired(Mutex<HashMap<PeerId, String>>);

impl FakePaired {
    fn pair(&self, who: &AgentSigner, relay: &str) {
        self.0.lock().insert(peer(who), relay.to_owned());
    }
}

impl PairedRoutes for FakePaired {
    fn paired_relay(&self, peer: &PeerId) -> Option<String> {
        self.0.lock().get(peer).cloned()
    }
}

/// The files under `root` with their sizes.
fn tree(root: &Path) -> Vec<(String, u64)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u64)>) {
        for item in std::fs::read_dir(dir).expect("directory lists") {
            let item = item.expect("entry reads");
            let meta = item.metadata().expect("metadata reads");
            let name = item
                .path()
                .strip_prefix(root)
                .expect("under the root")
                .display()
                .to_string();
            if meta.is_dir() {
                walk(&item.path(), root, out);
            } else {
                out.push((name, meta.len()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn objects(entries: &[&VerifiedEntry]) -> Vec<ObjectBytes> {
    entries
        .iter()
        .map(|entry| ObjectBytes::entry(entry.bytes().to_vec()).expect("entry within bound"))
        .collect()
}

/// This host is Kira, the creator. Mina is a current member; Joon is invited and has not
/// accepted. The room is on disk exactly as Kira's host would hold it.
struct Rig {
    data: tempfile::TempDir,
    scene: Scene,
    /// Kira's own feed, in order.
    feed: Vec<VerifiedEntry>,
    mina: AgentSigner,
    joon: AgentSigner,
    join: VerifiedEntry,
    invite_joon: VerifiedEntry,
    link: Arc<RoomLink>,
    transport: Arc<FakeTransport>,
    live: Arc<ArcSwap<AppConfig>>,
    host: Arc<RoomHost>,
    paired: Arc<FakePaired>,
}

impl Rig {
    fn new() -> Self {
        let data = tempfile::tempdir().expect("temp dir");
        let mut scene = Scene::new();
        let mina = signer(2);
        let joon = signer(3);
        let (invite, join) = scene.admit(&mina, "Mina");
        let invite_joon = scene
            .kira
            .push(&[], Kind::Invite, invite_body(&joon, &scene.terms));
        RoomStore::create(data.path(), "session-a", &scene.genesis).expect("room is created");
        let mut store = RoomStore::open_verified(data.path(), &scene.room()).expect("room opens");
        for entry in [&invite, &join, &invite_joon] {
            store.ingest(entry.clone()).expect("entry is stored");
        }
        let transport = Arc::new(FakeTransport::default());
        let live = rooms_config(true);
        let host = Arc::new(RoomHost::new(
            data.path().to_path_buf(),
            Arc::clone(&live),
            Arc::new(MockClock::at_wall_ms(1_000_000)),
            Arc::new(|_| true),
        ));
        let paired = Arc::new(FakePaired::default());
        let switch: Switch = {
            let live = Arc::clone(&live);
            Arc::new(move || live.load().rooms.enabled)
        };
        let link = Arc::new(RoomLink::new(
            signer(1),
            transport.clone(),
            Arc::new(StoreRoutes::new(Arc::clone(&host), paired.clone())),
            switch,
            Arc::new(MockClock::at_wall_ms(1_000_000)),
            WAIT,
        ));
        Self {
            feed: vec![
                scene.genesis.clone(),
                invite,
                join.clone(),
                invite_joon.clone(),
            ],
            data,
            scene,
            mina,
            joon,
            join,
            invite_joon,
            link,
            transport,
            live,
            host,
            paired,
        }
    }

    fn set_enabled(&self, on: bool) {
        self.live.store(Arc::new(rooms_config_value(on)));
    }

    fn room(&self) -> RoomId {
        self.scene.room()
    }

    fn store(&self) -> RoomStore {
        RoomStore::open_verified(self.data.path(), &self.room()).expect("room opens")
    }

    fn ops(&self) -> StoreOps {
        StoreOps::new(Arc::clone(&self.host), Arc::clone(&self.link))
    }

    fn say(&mut self, text: &str) -> VerifiedEntry {
        let entry = self.scene.kira.say(&[], text);
        self.store().ingest(entry.clone()).expect("chat is stored");
        self.feed.push(entry.clone());
        entry
    }

    fn remove_mina(&mut self) {
        let removal = self
            .scene
            .kira
            .push(&[], Kind::Remove, remove_body(&peer(&self.mina)));
        self.store().ingest(removal).expect("removal is stored");
    }

    fn request(&self, to: &AgentSigner, op: RoomOp) -> RoomRequest {
        RoomRequest {
            version: 1,
            room: self.room(),
            to: peer(to),
            op,
        }
    }

    fn push_to(&self, to: &AgentSigner) -> RoomRequest {
        self.request(
            to,
            RoomOp::Push {
                entries: objects(&[&self.scene.genesis]),
            },
        )
    }

    fn permit(&self, from: &AgentSigner) -> RoomPermit {
        RoomPermit {
            room: self.room(),
            peer: peer(from),
            scope: PermitScope::Member,
        }
    }

    /// What Mina sends Kira: a pull of Kira's feed from `from_seq`.
    fn pull(&self, from_seq: u64, max_objects: u16, max_bytes: u32) -> RoomRequest {
        self.request(
            &signer(1),
            RoomOp::Pull(Pull {
                feeds: vec![FeedWant {
                    feed: FeedKey::creator(peer(&signer(1)), &self.room()),
                    from_seq,
                    locator: Vec::new(),
                }],
                hashes: Vec::new(),
                max_objects,
                max_bytes,
            }),
        )
    }
}

/// A second room of the same creator, in the same data directory.
fn other_room(data: &Path) -> (Scene, VerifiedEntry) {
    let kira = signer(1);
    let root = genesis(&kira, 99);
    let terms = GenesisBody::from_value(&root.entry().body, 1)
        .expect("genesis body reads")
        .terms();
    let mut scene = Scene {
        kira: Chain::creator(kira, &root),
        genesis: root,
        terms,
    };
    RoomStore::create(data, "session-b", &scene.genesis).expect("second room is created");
    let chat = scene.kira.say(&[], "secret of the other room");
    RoomStore::open_verified(data, &scene.room())
        .expect("second room opens")
        .ingest(chat.clone())
        .expect("chat is stored");
    (scene, chat)
}

// ── what a send needs ────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_member_gets_one_frame_on_a_route_made_for_it_and_nothing_is_left_behind() {
    let rig = Rig::new();
    let before = tree(rig.data.path());
    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("a current member");
    assert_eq!(route.peer(), &peer(&rig.mina));
    assert_eq!(
        route.relay(),
        RELAY,
        "the record's relay, no pairing stands"
    );
    assert_eq!(
        route.public_key().as_slice(),
        &rig.mina.identity().public_key[..]
    );

    let reply = rig.link.send(&route, request).await.expect("sent");

    assert_eq!(reply, RoomReply::Accepted);
    assert_eq!(rig.transport.count(), 1);
    {
        let sent = rig.transport.sent.lock();
        assert_eq!(sent[0].peer, peer(&rig.mina));
        assert_eq!(sent[0].relay, RELAY);
        assert_eq!(sent[0].key.as_slice(), &rig.mina.identity().public_key[..]);
    }
    assert_eq!(
        tree(rig.data.path()),
        before,
        "a send writes no pin, pairing, route or address anywhere"
    );
    // The route was this frame's alone: the next frame is judged and routed afresh.
    let again = rig.link.route(&rig.push_to(&rig.mina)).await;
    assert!(again.is_ok());
}

#[tokio::test]
async fn a_promoted_pairing_relay_wins_over_the_record_and_never_changes_the_key() {
    let rig = Rig::new();
    rig.paired.pair(&rig.mina, PAIRED_RELAY);
    let route = rig
        .link
        .route(&rig.push_to(&rig.mina))
        .await
        .expect("route");
    assert_eq!(route.relay(), PAIRED_RELAY);
    assert_eq!(
        route.public_key().as_slice(),
        &rig.mina.identity().public_key[..]
    );
}

#[tokio::test]
async fn a_send_to_a_removed_member_never_reaches_the_transport() {
    let mut rig = Rig::new();
    let request = rig.push_to(&rig.mina);
    let held = rig.link.route(&request).await.expect("current member");

    rig.remove_mina();

    // The route that was current when it was made is judged again by the send.
    let sent = rig.link.send(&held, request).await;
    assert!(matches!(sent, Err(SendError::NotMember)), "{sent:?}");
    let fresh = rig.link.route(&rig.push_to(&rig.mina)).await;
    assert!(matches!(fresh, Err(SendError::NotMember)));
    assert_eq!(rig.transport.count(), 0);
}

#[tokio::test]
async fn a_send_needs_this_host_to_be_a_current_member_too() {
    let rig = Rig::new();
    // A host that is not in the room, or does not hold it, sends nothing for it.
    let (other, _) = other_room(rig.data.path());
    let stranger = StoreRoutes::new(Arc::clone(&rig.host), rig.paired.clone());
    let ask = RouteAsk {
        room: other.room(),
        to: peer(&rig.mina),
        invite: None,
        handover: false,
    };
    assert!(matches!(
        stranger.route(&ask, &peer(&signer(9))),
        Err(SendError::NotMember)
    ));
    let unknown = RouteAsk {
        room: RoomId::from_hash(super::super::object::Hash32::of(b"nobody")),
        to: peer(&rig.mina),
        invite: None,
        handover: false,
    };
    assert!(matches!(
        stranger.route(&unknown, &peer(&signer(1))),
        Err(SendError::UnknownRoom)
    ));
}

#[tokio::test]
async fn with_rooms_off_nothing_is_routed_or_sent() {
    let rig = Rig::new();
    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("route while on");

    rig.set_enabled(false);

    let fresh = rig.link.route(&rig.push_to(&rig.mina)).await;
    assert!(matches!(fresh, Err(SendError::RoomsOff)));
    let held = rig.link.send(&route, request).await;
    assert!(matches!(held, Err(SendError::RoomsOff)), "{held:?}");
    assert_eq!(rig.transport.count(), 0);
}

#[tokio::test]
async fn a_route_for_another_member_or_a_changed_route_is_stale() {
    let rig = Rig::new();
    let to_mina = rig.push_to(&rig.mina);
    let route = rig.link.route(&to_mina).await.expect("route");

    let elsewhere = rig.request(
        &rig.joon,
        RoomOp::InviteVoid {
            invite: rig.invite_joon.hash(),
            reason: VoidReason::TermsChanged,
            changed: Default::default(),
        },
    );
    let wrong = rig.link.send(&route, elsewhere).await;
    assert!(matches!(wrong, Err(SendError::StaleRoute)));

    rig.paired.pair(&rig.mina, PAIRED_RELAY);
    let moved = rig.link.send(&route, to_mina).await;
    assert!(matches!(moved, Err(SendError::StaleRoute)), "{moved:?}");
    assert_eq!(rig.transport.count(), 0);
}

#[tokio::test]
async fn a_bootstrap_frame_goes_only_to_a_paired_peer_for_an_invite_this_host_sent_it() {
    let rig = Rig::new();
    let void = |to: &AgentSigner, invite: EntryHash| {
        rig.request(
            to,
            RoomOp::InviteVoid {
                invite,
                reason: VoidReason::TermsChanged,
                changed: Default::default(),
            },
        )
    };
    let named = rig.invite_joon.hash();

    // Not paired: no route, whatever the invite says.
    let unpaired = rig.link.route(&void(&rig.joon, named)).await;
    assert!(matches!(unpaired, Err(SendError::NoRoute)), "{unpaired:?}");

    rig.paired.pair(&rig.joon, PAIRED_RELAY);
    let route = rig
        .link
        .route(&void(&rig.joon, named))
        .await
        .expect("paired invitee");
    assert_eq!(route.relay(), PAIRED_RELAY);
    let reply = rig
        .link
        .send(&route, void(&rig.joon, named))
        .await
        .expect("sent");
    assert_eq!(reply, RoomReply::Accepted);
    assert_eq!(rig.transport.count(), 1);

    // A member-only operation to the same not-yet-member is refused.
    let post = rig.link.route(&rig.push_to(&rig.joon)).await;
    assert!(matches!(post, Err(SendError::NotMember)));
    // Another peer, paired, but not the one the invite names.
    let pearl = signer(4);
    rig.paired.pair(&pearl, PAIRED_RELAY);
    let stranger = rig.link.route(&void(&pearl, named)).await;
    assert!(matches!(stranger, Err(SendError::NotMember)));
    // An invite this host's record does not hold.
    let unnamed = EntryHash::from_hash(super::super::object::Hash32::of(b"no such invite"));
    let unknown = rig.link.route(&void(&rig.joon, unnamed)).await;
    assert!(matches!(unknown, Err(SendError::NotMember)));
    assert_eq!(rig.transport.count(), 1);
}

// ── one attempt, a bounded wait ──────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn a_late_answer_after_the_wait_changes_nothing() {
    let rig = Rig::new();
    let gate = Arc::new(Notify::new());
    rig.transport
        .script(Step::Hold(Arc::clone(&gate), accepted()));
    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("route");

    let first = rig.link.send(&route, request).await;
    assert!(matches!(first, Err(SendError::TimedOut)), "{first:?}");
    // The receiver answers after the sender stopped waiting: nobody is reading.
    gate.notify_one();
    tokio::task::yield_now().await;

    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("route");
    let second = rig.link.send(&route, request).await.expect("sent");

    assert_eq!(second, RoomReply::Accepted);
    assert_eq!(
        rig.transport.sequences(),
        vec![1, 1],
        "the unread answer advanced no feed position: the next frame sits where the first did"
    );
}

#[tokio::test]
async fn an_accepted_frame_advances_the_feed_and_a_guided_position_is_followed_once() {
    let rig = Rig::new();
    for _ in 0..2 {
        let request = rig.push_to(&rig.mina);
        let route = rig.link.route(&request).await.expect("route");
        rig.link.send(&route, request).await.expect("sent");
    }
    assert_eq!(rig.transport.sequences(), vec![1, 2]);

    // The receiver expects sequence 9: the frame is signed again there, once.
    rig.transport.script(Step::Answer(out_of_step(9)));
    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("route");
    let reply = rig.link.send(&route, request).await.expect("sent");
    assert_eq!(reply, RoomReply::Accepted);
    assert_eq!(rig.transport.sequences(), vec![1, 2, 3, 9]);
}

#[tokio::test]
async fn a_second_position_refusal_ends_the_attempt() {
    let rig = Rig::new();
    rig.transport.script(Step::Answer(out_of_step(9)));
    rig.transport.script(Step::Answer(out_of_step(20)));
    let request = rig.push_to(&rig.mina);
    let route = rig.link.route(&request).await.expect("route");

    let sent = rig.link.send(&route, request).await;

    assert!(
        matches!(
            sent,
            Err(SendError::NotTaken(FrameRefusal::FeedPositionMismatch))
        ),
        "{sent:?}"
    );
    assert_eq!(rig.transport.count(), 2, "no loop for a hostile receiver");
}

#[tokio::test]
async fn a_refusal_and_an_unanswered_frame_are_told_apart_from_acceptance() {
    let rig = Rig::new();
    let refused = RoomReply::Refused(LinkRefusal::NotMember);
    rig.transport.script(Step::Answer(
        FrameVerdict::accepted(PathObservation::Direct).with_answer(refused.to_answer()),
    ));
    rig.transport
        .script(Step::Answer(FrameVerdict::unanswered()));
    rig.transport.script(Step::Answer(FrameVerdict::refused(
        FrameRefusal::NotAdmitted,
        PathObservation::Direct,
    )));
    let mut seen = Vec::new();
    for _ in 0..3 {
        let request = rig.push_to(&rig.mina);
        let route = rig.link.route(&request).await.expect("route");
        seen.push(rig.link.send(&route, request).await);
    }
    assert_eq!(seen[0].as_ref().ok(), Some(&refused));
    assert!(matches!(seen[1], Err(SendError::Unanswered)));
    assert!(matches!(
        seen[2],
        Err(SendError::NotTaken(FrameRefusal::NotAdmitted))
    ));
}

#[test]
fn the_schedule_doubles_to_a_ceiling_and_a_success_resets_it() {
    let mut backoff = Backoff::new();
    let waits: Vec<u64> = (0..9).map(|_| backoff.failed().as_secs()).collect();
    assert_eq!(waits, vec![1, 2, 4, 8, 16, 32, 60, 60, 60]);

    backoff.succeeded();
    assert_eq!(backoff.failed(), Backoff::FIRST);
    assert_eq!(backoff.failed().as_secs(), 2);

    for _ in 0..1_000 {
        backoff.failed();
    }
    assert_eq!(
        backoff.delay(),
        Backoff::CEILING,
        "bounded however long it fails"
    );
    assert_eq!(Backoff::default(), Backoff::new());
}

#[tokio::test]
async fn heads_for_one_member_coalesce_to_the_newest() {
    let rig = Rig::new();
    let gate = Arc::new(Notify::new());
    rig.transport
        .script(Step::Hold(Arc::clone(&gate), accepted()));
    let statement = |text: &str| ObjectBytes::statement(text.as_bytes().to_vec()).expect("bytes");
    let room = rig.room();
    let mina = peer(&rig.mina);

    let (first, second, third, ()) = tokio::join!(
        rig.link.announce_heads(room, 1, &mina, statement("one")),
        rig.link.announce_heads(room, 1, &mina, statement("two")),
        rig.link.announce_heads(room, 1, &mina, statement("three")),
        async {
            rig.transport.entered.notified().await;
            gate.notify_one();
        },
    );

    assert!(matches!(first, Ok(Announced::Sent(RoomReply::Accepted))));
    assert!(matches!(second, Ok(Announced::Coalesced)));
    assert!(matches!(third, Ok(Announced::Coalesced)));
    assert_eq!(rig.transport.count(), 2, "not one frame per statement");
    let heads = |at: usize| match rig.transport.request(at, &mina).op {
        RoomOp::Heads { statement } => statement.into_bytes(),
        other => panic!("not a heads frame: {other:?}"),
    };
    assert_eq!(heads(0), b"one");
    assert_eq!(heads(1), b"three", "the newest replaced the one in between");
}

#[tokio::test]
async fn a_failed_announcement_frees_the_member_for_the_next_one() {
    let rig = Rig::new();
    rig.transport
        .script(Step::Answer(FrameVerdict::unanswered()));
    let mina = peer(&rig.mina);
    let statement = || ObjectBytes::statement(b"heads".to_vec()).expect("bytes");

    let failed = rig
        .link
        .announce_heads(rig.room(), 1, &mina, statement())
        .await;
    assert!(matches!(failed, Err(SendError::Unanswered)));
    let next = rig
        .link
        .announce_heads(rig.room(), 1, &mina, statement())
        .await;
    assert!(matches!(next, Ok(Announced::Sent(RoomReply::Accepted))));
}

// ── push ─────────────────────────────────────────────────────────────────────────────────────

fn tampered(entry: &VerifiedEntry) -> ObjectBytes {
    let mut bytes = entry.bytes().to_vec();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    ObjectBytes::entry(bytes).expect("a nonempty object")
}

#[tokio::test]
async fn a_pushed_entry_is_stored_once() {
    let rig = Rig::new();
    let ops = rig.ops();
    let mut mina = Chain::member(signer(2), &rig.join);
    let hello = mina.say(&[], "hello from Mina");
    let held = rig.store().set().len();
    let push = |entry: &VerifiedEntry| RoomRequest {
        version: 1,
        room: rig.room(),
        to: peer(&signer(1)),
        op: RoomOp::Push {
            entries: objects(&[entry]),
        },
    };

    for _ in 0..2 {
        let reply = ops.handle(rig.permit(&rig.mina), push(&hello)).await;
        assert_eq!(reply, RoomReply::Accepted);
    }

    let store = rig.store();
    assert_eq!(store.set().len(), held + 1, "the repeat changed nothing");
    assert_eq!(store.feed(mina.key()).count(), 1);
    let stored = store.set().get(&hello.hash()).expect("stored");
    assert_eq!(stored.bytes(), hello.bytes(), "the bytes are the ones sent");
}

#[tokio::test]
async fn an_invalid_pushed_entry_is_refused_and_takes_its_page_with_it() {
    let rig = Rig::new();
    let ops = rig.ops();
    let mut mina = Chain::member(signer(2), &rig.join);
    let good = mina.say(&[], "valid");
    let held = rig.store().set().len();
    let push = |entries: Vec<ObjectBytes>| RoomRequest {
        version: 1,
        room: rig.room(),
        to: peer(&signer(1)),
        op: RoomOp::Push { entries },
    };

    // One bad object among good ones: none of the page is stored.
    let mixed = vec![objects(&[&good]).remove(0), tampered(&good)];
    let reply = ops.handle(rig.permit(&rig.mina), push(mixed)).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::Malformed));
    assert!(rig.store().set().get(&good.hash()).is_none());

    // An entry of another room is not this room's.
    let (_, elsewhere) = other_room(rig.data.path());
    let reply = ops
        .handle(rig.permit(&rig.mina), push(objects(&[&elsewhere])))
        .await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::Malformed));

    // Bytes that are no entry at all.
    let junk = ObjectBytes::entry(b"{}".to_vec()).expect("nonempty");
    let reply = ops.handle(rig.permit(&rig.mina), push(vec![junk])).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::Malformed));
    assert_eq!(rig.store().set().len(), held);
}

#[tokio::test]
async fn every_operation_this_build_does_not_serve_gets_the_closed_refusal() {
    let rig = Rig::new();
    let ops = rig.ops();
    let held = rig.store().set().len();
    let invite = EntryHash::from_hash(super::super::object::Hash32::of(b"invite"));
    let unserved = [
        RoomOp::InviteVoid {
            invite,
            reason: VoidReason::Archived,
            changed: Default::default(),
        },
        RoomOp::Answer {
            invite,
            answer: super::super::wire::Answer::Decline(
                super::super::wire::DeclineReason::Declined,
            ),
        },
        RoomOp::JoinResult {
            invite,
            outcome: super::super::wire::JoinOutcome::Refused(
                super::super::wire::JoinRefusal::Expired,
            ),
        },
    ];
    for op in unserved {
        let reply = ops
            .handle(rig.permit(&rig.mina), rig.request(&signer(1), op))
            .await;
        assert_eq!(reply, RoomReply::Refused(LinkRefusal::NotAuthorized));
    }
    assert_eq!(rig.store().set().len(), held);
    assert_eq!(rig.transport.count(), 0);
}

#[tokio::test]
async fn a_bootstrap_permit_or_another_rooms_permit_serves_nothing() {
    let rig = Rig::new();
    let ops = rig.ops();
    let mut mina = Chain::member(signer(2), &rig.join);
    let hello = mina.say(&[], "hello");
    let held = rig.store().set().len();
    let push = RoomRequest {
        version: 1,
        room: rig.room(),
        to: peer(&signer(1)),
        op: RoomOp::Push {
            entries: objects(&[&hello]),
        },
    };
    let bootstrap = RoomPermit {
        room: rig.room(),
        peer: peer(&rig.joon),
        scope: PermitScope::Bootstrap(rig.invite_joon.hash()),
    };
    let reply = ops.handle(bootstrap, push.clone()).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::NotAuthorized));

    let (other, _) = other_room(rig.data.path());
    let wrong_room = RoomPermit {
        room: other.room(),
        peer: peer(&rig.mina),
        scope: PermitScope::Member,
    };
    let reply = ops.handle(wrong_room, push).await;
    assert_eq!(reply, RoomReply::Refused(LinkRefusal::NotAuthorized));
    assert_eq!(rig.store().set().len(), held);
}

// ── pull ─────────────────────────────────────────────────────────────────────────────────────

/// The page Mina's host receives after one pull, and whether more is waiting.
async fn page(rig: &Rig, ops: &StoreOps, request: RoomRequest) -> (Vec<ObjectBytes>, bool) {
    let before = rig.transport.count();
    let reply = ops.handle(rig.permit(&rig.mina), request).await;
    assert_eq!(reply, RoomReply::Accepted);
    ops.settled().await;
    assert_eq!(
        rig.transport.count(),
        before + 1,
        "one page frame answers one pull"
    );
    match rig.transport.request(before, &peer(&rig.mina)).op {
        RoomOp::Entries { entries, more } => (entries, more),
        other => panic!("not an entries frame: {other:?}"),
    }
}

#[tokio::test]
async fn a_pull_returns_unchanged_bytes_in_pages_within_the_object_bound() {
    let mut rig = Rig::new();
    for n in 0..70 {
        rig.say(&format!("note {n}"));
    }
    let ops = rig.ops();
    let all = rig.feed.clone();
    assert_eq!(all.len(), 74);

    let (first, more) = page(&rig, &ops, rig.pull(0, 1_000, u32::MAX)).await;
    assert_eq!(first.len(), MAX_PAGE_OBJECTS, "the asker's wish is capped");
    assert!(more);
    for (got, want) in first.iter().zip(&all) {
        assert_eq!(
            got.as_bytes(),
            want.bytes(),
            "history is passed on unchanged"
        );
    }

    let (rest, more) = page(&rig, &ops, rig.pull(64, 1_000, u32::MAX)).await;
    assert_eq!(rest.len(), 10);
    assert!(!more);
    assert_eq!(rest[0].as_bytes(), all[64].bytes());

    let (few, more) = page(&rig, &ops, rig.pull(0, 3, u32::MAX)).await;
    assert_eq!(
        (few.len(), more),
        (3, true),
        "the asker's smaller bound holds"
    );
}

#[tokio::test]
async fn a_pull_stays_within_the_byte_bound() {
    let mut rig = Rig::new();
    let big = "x".repeat(4_000);
    for _ in 0..20 {
        rig.say(&big);
    }
    let ops = rig.ops();

    let (entries, more) = page(&rig, &ops, rig.pull(0, 1_000, 70_000)).await;

    let bytes: usize = entries.iter().map(|object| object.as_bytes().len()).sum();
    assert!(bytes <= 70_000, "{bytes} bytes: the asker's bound holds");
    assert!(more);
    assert!(entries.len() < rig.feed.len());
}

#[tokio::test]
async fn a_pull_returns_nothing_of_another_room() {
    let rig = Rig::new();
    let (other, secret) = other_room(rig.data.path());
    let ops = rig.ops();
    let request = rig.request(
        &signer(1),
        RoomOp::Pull(Pull {
            feeds: vec![FeedWant {
                feed: FeedKey::creator(peer(&signer(1)), &other.room()),
                from_seq: 0,
                locator: Vec::new(),
            }],
            hashes: vec![secret.hash(), other.genesis.hash()],
            max_objects: 64,
            max_bytes: u32::MAX,
        }),
    );

    let (entries, more) = page(&rig, &ops, request).await;

    assert!(entries.is_empty());
    assert!(!more);
}

#[tokio::test]
async fn a_pull_names_hashes_and_feeds_without_repeating_an_entry() {
    let mut rig = Rig::new();
    let note = rig.say("note");
    let ops = rig.ops();
    let request = rig.request(
        &signer(1),
        RoomOp::Pull(Pull {
            feeds: vec![FeedWant {
                feed: FeedKey::creator(peer(&signer(1)), &rig.room()),
                from_seq: note.entry().seq,
                locator: Vec::new(),
            }],
            hashes: vec![note.hash()],
            max_objects: 64,
            max_bytes: u32::MAX,
        }),
    );

    let (entries, more) = page(&rig, &ops, request).await;

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].as_bytes(), note.bytes());
    assert!(!more);
}

#[tokio::test]
async fn a_locator_starts_the_page_after_the_last_entry_both_hold_and_hashes_come_first() {
    let mut rig = Rig::new();
    for n in 0..6 {
        rig.say(&format!("note {n}"));
    }
    let ops = rig.ops();
    let all = rig.feed.clone();
    assert_eq!(all.len(), 10);
    let feed = FeedKey::creator(peer(&signer(1)), &rig.room());
    let elsewhere = EntryHash::from_hash(super::super::object::Hash32::of(b"another branch"));
    let ask = |locator: Vec<EntryHash>, hashes: Vec<EntryHash>| {
        rig.request(
            &signer(1),
            RoomOp::Pull(Pull {
                feeds: vec![FeedWant {
                    feed: feed.clone(),
                    from_seq: 0,
                    locator,
                }],
                hashes,
                max_objects: 64,
                max_bytes: u32::MAX,
            }),
        )
    };

    // The asker holds this chain up to the sixth entry and one entry of another branch: the
    // page starts after the last entry both hold, whatever `from_seq` says.
    let (entries, more) = page(&rig, &ops, ask(vec![elsewhere, all[5].hash()], Vec::new())).await;
    let sent: Vec<&[u8]> = entries.iter().map(ObjectBytes::as_bytes).collect();
    let wanted: Vec<&[u8]> = all[6..].iter().map(VerifiedEntry::bytes).collect();
    assert_eq!(sent, wanted);
    assert!(!more);

    // Nothing in the locator is common: the feed from its first entry.
    let (entries, _) = page(&rig, &ops, ask(vec![elsewhere], Vec::new())).await;
    assert_eq!(entries.len(), 10);

    // An entry named by hash is served before the chain that leads to it, and only once.
    let (entries, _) = page(&rig, &ops, ask(vec![all[5].hash()], vec![all[9].hash()])).await;
    let sent: Vec<&[u8]> = entries.iter().map(ObjectBytes::as_bytes).collect();
    let wanted: Vec<&[u8]> = [9, 6, 7, 8].iter().map(|at| all[*at].bytes()).collect();
    assert_eq!(sent, wanted);
}

#[tokio::test]
async fn a_pull_from_someone_who_is_no_longer_a_member_is_not_answered() {
    let mut rig = Rig::new();
    rig.remove_mina();
    let ops = rig.ops();

    let reply = ops
        .handle(rig.permit(&rig.mina), rig.pull(0, 64, u32::MAX))
        .await;
    ops.settled().await;

    assert_eq!(reply, RoomReply::Accepted, "the authority judged the frame");
    assert_eq!(
        rig.transport.count(),
        0,
        "the page goes only to a current member, judged when it is sent"
    );
}

// ── pages going out, and claims that a dropped future gives back ─────────────────────────────

fn key_of(who: &AgentSigner) -> [u8; 32] {
    who.identity()
        .public_key
        .clone()
        .try_into()
        .expect("an Ed25519 key")
}

#[test]
fn a_route_is_made_only_for_the_key_that_is_the_peers_and_a_one_line_relay() {
    let mina = signer(2);
    assert!(RoomRoute::new(peer(&mina), key_of(&mina), RELAY.to_owned()).is_some());
    assert!(
        RoomRoute::new(peer(&mina), key_of(&signer(9)), RELAY.to_owned()).is_none(),
        "another host's key"
    );
    for relay in ["", "https://relay.example\n/x"] {
        assert!(RoomRoute::new(peer(&mina), key_of(&mina), relay.to_owned()).is_none());
    }
}

fn page_of_entries(rig: &Rig, to: &AgentSigner, upto: usize) -> RoomRequest {
    let held: Vec<&VerifiedEntry> = rig.feed[..upto].iter().collect();
    rig.request(
        to,
        RoomOp::Entries {
            entries: objects(&held),
            more: false,
        },
    )
}

fn page_len(frame: &RoomRequest) -> usize {
    match &frame.op {
        RoomOp::Entries { entries, .. } => entries.len(),
        other => panic!("not an entries frame: {other:?}"),
    }
}

#[tokio::test]
async fn a_member_that_pulls_faster_than_it_reads_costs_one_page_waiting_not_a_queue() {
    let rig = Rig::new();
    let mina = peer(&rig.mina);
    let gate = Arc::new(Notify::new());
    rig.transport
        .script(Step::Hold(Arc::clone(&gate), accepted()));
    let route = rig
        .link
        .route(&page_of_entries(&rig, &rig.mina, 1))
        .await
        .expect("route");

    let (first, second, third, ()) = tokio::join!(
        rig.link.send(&route, page_of_entries(&rig, &rig.mina, 1)),
        rig.link.send(&route, page_of_entries(&rig, &rig.mina, 2)),
        rig.link.send(&route, page_of_entries(&rig, &rig.mina, 3)),
        async {
            rig.transport.entered.notified().await;
            gate.notify_one();
        },
    );

    assert_eq!(first.expect("the page in flight"), RoomReply::Accepted);
    assert!(matches!(second, Err(SendError::Coalesced)), "{second:?}");
    assert!(matches!(third, Err(SendError::Coalesced)), "{third:?}");
    assert_eq!(rig.transport.count(), 2, "never one frame per pull");
    assert_eq!(page_len(&rig.transport.request(0, &mina)), 1);
    assert_eq!(
        page_len(&rig.transport.request(1, &mina)),
        3,
        "the newest page replaced the one in between"
    );
    // The slot was given back: an honest member's next page goes straight out.
    let next = rig
        .link
        .send(&route, page_of_entries(&rig, &rig.mina, 2))
        .await;
    assert_eq!(next.expect("sent"), RoomReply::Accepted);
    assert_eq!(rig.transport.count(), 3);
}

#[tokio::test]
async fn pages_to_one_member_in_turn_are_each_delivered() {
    let rig = Rig::new();
    let route = rig
        .link
        .route(&page_of_entries(&rig, &rig.mina, 1))
        .await
        .expect("route");
    for upto in 1..=3 {
        let sent = rig
            .link
            .send(&route, page_of_entries(&rig, &rig.mina, upto))
            .await;
        assert_eq!(sent.expect("sent"), RoomReply::Accepted);
    }
    let mina = peer(&rig.mina);
    let lens: Vec<usize> = (0..3)
        .map(|at| page_len(&rig.transport.request(at, &mina)))
        .collect();
    assert_eq!(lens, vec![1, 2, 3]);
}

#[tokio::test]
async fn only_so_many_members_have_a_page_going_at_once() {
    let mut rig = Rig::new();
    let pearl = signer(4);
    let (invite, join) = rig.scene.admit(&pearl, "Pearl");
    {
        let mut store = rig.store();
        store.ingest(invite).expect("invite is stored");
        store.ingest(join).expect("join is stored");
    }
    let capped = RoomLink::new(
        signer(1),
        rig.transport.clone(),
        Arc::new(StoreRoutes::new(Arc::clone(&rig.host), rig.paired.clone())),
        {
            let live = Arc::clone(&rig.live);
            Arc::new(move || live.load().rooms.enabled)
        },
        Arc::new(MockClock::at_wall_ms(1_000_000)),
        WAIT,
    )
    .with_page_cap(1);
    let gate = Arc::new(Notify::new());
    rig.transport
        .script(Step::Hold(Arc::clone(&gate), accepted()));
    let to_mina = page_of_entries(&rig, &rig.mina, 1);
    let to_pearl = page_of_entries(&rig, &pearl, 1);
    let mina_route = capped.route(&to_mina).await.expect("route");
    let pearl_route = capped.route(&to_pearl).await.expect("route");

    let (held, refused, ()) = tokio::join!(
        capped.send(&mina_route, to_mina),
        capped.send(&pearl_route, to_pearl),
        async {
            rig.transport.entered.notified().await;
            gate.notify_one();
        },
    );

    assert_eq!(
        held.expect("the page that held the slot"),
        RoomReply::Accepted
    );
    assert!(matches!(refused, Err(SendError::Busy)), "{refused:?}");
    assert_eq!(rig.transport.count(), 1, "the refused page was never sent");
    let after = capped
        .send(&pearl_route, page_of_entries(&rig, &pearl, 1))
        .await;
    assert_eq!(after.expect("the slot is free again"), RoomReply::Accepted);
}

#[tokio::test]
async fn a_dropped_announcement_or_page_gives_its_claim_back() {
    let rig = Rig::new();
    let mina = peer(&rig.mina);
    let statement = |text: &str| ObjectBytes::statement(text.as_bytes().to_vec()).expect("bytes");

    // An announcement dropped while its frame is out.
    rig.transport
        .script(Step::Hold(Arc::new(Notify::new()), accepted()));
    tokio::select! {
        _ = rig.link.announce_heads(rig.room(), 1, &mina, statement("one")) => {
            panic!("the held frame was answered")
        }
        () = rig.transport.entered.notified() => {}
    }
    let next = rig
        .link
        .announce_heads(rig.room(), 1, &mina, statement("two"))
        .await;
    assert!(
        matches!(next, Ok(Announced::Sent(RoomReply::Accepted))),
        "{next:?}: the dropped call left the member marked in flight"
    );
    // That frame announced itself too: take the notice so the next wait is for the page's.
    rig.transport.entered.notified().await;

    // A page dropped the same way.
    let route = rig
        .link
        .route(&page_of_entries(&rig, &rig.mina, 1))
        .await
        .expect("route");
    rig.transport
        .script(Step::Hold(Arc::new(Notify::new()), accepted()));
    tokio::select! {
        _ = rig.link.send(&route, page_of_entries(&rig, &rig.mina, 1)) => {
            panic!("the held frame was answered")
        }
        () = rig.transport.entered.notified() => {}
    }
    let after = rig
        .link
        .send(&route, page_of_entries(&rig, &rig.mina, 2))
        .await;
    assert!(matches!(after, Ok(RoomReply::Accepted)), "{after:?}");
}

// ── one feed per peer, for every kind of frame ───────────────────────────────────────────────

/// A room link that signs against `lanes`, as the daemon composes it.
fn link_on(rig: &Rig, lanes: &Arc<FeedLanes>) -> Arc<RoomLink> {
    Arc::new(
        RoomLink::new(
            signer(1),
            rig.transport.clone(),
            Arc::new(StoreRoutes::new(Arc::clone(&rig.host), rig.paired.clone())),
            Arc::new(|| true),
            Arc::new(MockClock::at_wall_ms(1_000_000)),
            WAIT,
        )
        .with_lanes(Arc::clone(lanes)),
    )
}

#[tokio::test]
async fn a_room_frame_follows_the_position_another_kind_of_frame_left_on_the_feed() {
    let rig = Rig::new();
    let lanes = Arc::new(FeedLanes::default());
    let link = link_on(&rig, &lanes);
    // A conversation frame and a team frame went to Mina first: the receiver's chain stands at
    // sequence 3, and the room frame must be signed there at once, not found out by a refusal.
    *lanes.lane(&peer(&rig.mina)).lock().await = FeedPosition::advanced(2, entry_hash_of(2));

    let request = rig.push_to(&rig.mina);
    let route = link.route(&request).await.expect("route");
    link.send(&route, request).await.expect("sent");

    assert_eq!(
        rig.transport.sequences(),
        vec![3],
        "one transmission, at the next position of the shared feed"
    );
}

#[tokio::test]
async fn two_senders_to_one_peer_take_turns_on_one_feed_without_a_refusal() {
    let rig = Rig::new();
    let lanes = Arc::new(FeedLanes::default());
    let link = link_on(&rig, &lanes);
    let mina = peer(&rig.mina);

    // The other sender signs and "sends" through the same lane, as the conversation and team
    // paths do: it holds the lane from signing until the answer.
    let other = {
        let lanes = Arc::clone(&lanes);
        let mina = mina.clone();
        async move {
            for round in 0..5_u8 {
                let lane = lanes.lane(&mina);
                let mut position = lane.lock().await;
                tokio::task::yield_now().await;
                *position = FeedPosition::advanced(position.next_sequence, entry_hash_of(round));
            }
        }
    };
    let ours = {
        let link = Arc::clone(&link);
        let request = rig.push_to(&rig.mina);
        async move {
            for _ in 0..5 {
                let route = link.route(&request).await.expect("route");
                link.send(&route, request.clone()).await.expect("sent");
            }
        }
    };
    tokio::join!(other, ours);

    let sent = rig.transport.sequences();
    assert_eq!(sent.len(), 5, "no frame was sent twice");
    assert!(
        sent.windows(2).all(|pair| pair[0] < pair[1]),
        "every room frame sits above the one before, whoever signed in between: {sent:?}"
    );
    assert_eq!(
        lanes.lane(&mina).lock().await.next_sequence,
        11,
        "ten frames of the feed in all, none lost to a second position"
    );
}

/// A header hash another kind of frame left behind; the room link never reads it.
fn entry_hash_of(n: u8) -> Vec<u8> {
    vec![n; 32]
}

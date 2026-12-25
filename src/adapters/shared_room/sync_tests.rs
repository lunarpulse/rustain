//! Tests of head statements and catch-up (AD-2801 rule 4, AD-2805). Each host is a real room
//! host over its own data directory with the sync half every `StoreOps` owns; the network
//! between them is an in-process transport that delivers a frame through the receiver's
//! admission and handler, and can take a host down or lose the pages sent to one. Clocks are
//! injected; every pass of the sync loop is driven by the test.

use std::path::Path;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde_json::Value;

use super::super::admission::{PermitScope, RoomAuthority, RoomPermit};
use super::super::evidence::{RecordOutcome, covering, record_outcome};
use super::super::fold::MAX_STATEMENTS_PER_ATTESTER;
use super::super::link::{
    Announced, PairedRoutes, RoomOps, RoomRoute, RoomTransport, StoreOps, StoreRoutes,
};
use super::super::object::{
    Actor, EntryHash, FeedKey, Hash32, RefusalReason, RefusedBody, VerifiedEntry, verify_entry,
};
use super::super::profile::{Kind, MAX_ENTRY_BYTES};
use super::super::store::{Draft, RoomStore};
use super::super::tests::{Chain, Scene, genesis, permutations, remove_body, set_of, signer, text};
use super::super::wire::{VerifiedHop, decode_link};
use super::*;
use crate::adapters::rap::AgentSigner;
use crate::domain::clock::MockClock;
use crate::domain::models::{
    AgentEnvelope, AppConfig, FrameRefusal, FrameVerdict, PathObservation,
};
use crate::domain::ports::PeerTransportError;

const WAIT: Duration = Duration::from_secs(5);

fn peer(who: &AgentSigner) -> PeerId {
    who.identity().peer_id.clone()
}

// ── the network ──────────────────────────────────────────────────────────────────────────────

type Hosted = (Arc<RoomHost>, Arc<StoreOps>);

/// What one frame carried: its operation and the entries in it.
type Frame = (PeerId, &'static str, Vec<EntryHash>);

#[derive(Default)]
struct Net {
    nodes: Mutex<HashMap<PeerId, Hosted>>,
    down: Mutex<HashSet<PeerId>>,
    /// Pages sent to these hosts are lost on the way.
    withheld: Mutex<HashSet<PeerId>>,
    /// The next frame sent to each of these hosts is refused as not admitted (its member hint
    /// is not built yet).
    unadmitted: Mutex<HashSet<PeerId>>,
    frames: Mutex<Vec<Frame>>,
}

impl Net {
    fn take_down(&self, who: &PeerId) {
        self.down.lock().insert(who.clone());
    }

    fn bring_up(&self, who: &PeerId) {
        self.down.lock().remove(who);
    }

    fn withhold_pages(&self, from: &PeerId) {
        self.withheld.lock().insert(from.clone());
    }

    fn release_pages(&self, to: &PeerId) {
        self.withheld.lock().remove(to);
    }

    fn refuse_next_as_not_admitted(&self, to: &PeerId) {
        self.unadmitted.lock().insert(to.clone());
    }

    /// Frames of `name` sent to `to`, delivered or not.
    fn count(&self, to: &PeerId, name: &str) -> usize {
        self.sent(to, name).len()
    }

    /// The entries of each frame of `name` sent to `to`, in the order sent.
    fn sent(&self, to: &PeerId, name: &str) -> Vec<Vec<EntryHash>> {
        self.frames
            .lock()
            .iter()
            .filter(|(peer, op, _)| peer == to && *op == name)
            .map(|(_, _, carried)| carried.clone())
            .collect()
    }

    /// Where the newest pull was sent.
    fn last_pull_target(&self) -> Option<PeerId> {
        self.frames
            .lock()
            .iter()
            .rev()
            .find(|(_, op, _)| *op == "pull")
            .map(|(peer, _, _)| peer.clone())
    }

    fn any_frame_to(&self, to: &PeerId) -> usize {
        self.frames
            .lock()
            .iter()
            .filter(|(peer, _, _)| peer == to)
            .count()
    }
}

fn describe(op: &RoomOp) -> (&'static str, Vec<EntryHash>) {
    let hashes = |entries: &[ObjectBytes]| -> Vec<EntryHash> {
        entries
            .iter()
            .filter_map(|bytes| verify_entry(bytes.as_bytes()).ok())
            .map(|entry| entry.hash())
            .collect()
    };
    match op {
        RoomOp::Heads { .. } => ("heads", Vec::new()),
        RoomOp::Pull(_) => ("pull", Vec::new()),
        RoomOp::Entries { entries, .. } => ("entries", hashes(entries)),
        RoomOp::Push { entries } => ("push", hashes(entries)),
        _ => ("other", Vec::new()),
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
        let (name, carried) = describe(&request.op);
        self.frames.lock().push((to.clone(), name, carried));
        if self.down.lock().contains(&to) {
            return Err(PeerTransportError::Closed);
        }
        if self.unadmitted.lock().remove(&to) {
            return Ok(FrameVerdict::refused(
                FrameRefusal::NotAdmitted,
                PathObservation::Direct,
            ));
        }
        if name == "entries" && self.withheld.lock().contains(&to) {
            return Err(PeerTransportError::Closed);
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

/// Every member is routed by the record: no pairing stands for anybody.
struct NoPairs;

impl PairedRoutes for NoPairs {
    fn paired_relay(&self, _peer: &PeerId) -> Option<String> {
        None
    }
}

// ── one host ─────────────────────────────────────────────────────────────────────────────────

struct Node {
    signer: AgentSigner,
    peer: PeerId,
    data: tempfile::TempDir,
    clock: Arc<MockClock>,
    host: Arc<RoomHost>,
    link: Arc<RoomLink>,
    ops: Arc<StoreOps>,
}

impl Node {
    fn new(net: &Arc<Net>, seed: u8) -> Self {
        let signer = signer(seed);
        let mut config = AppConfig::default();
        config.rooms.enabled = true;
        let live = Arc::new(ArcSwap::from_pointee(config));
        let clock = Arc::new(MockClock::at_wall_ms(1_000_000));
        let data = tempfile::tempdir().expect("temp dir");
        let host = Arc::new(RoomHost::new(
            data.path().to_path_buf(),
            Arc::clone(&live),
            clock.clone(),
            Arc::new(|_| true),
        ));
        let link = Arc::new(RoomLink::new(
            signer.clone(),
            net.clone(),
            Arc::new(StoreRoutes::new(Arc::clone(&host), Arc::new(NoPairs))),
            Arc::new(move || live.load().rooms.enabled),
            clock.clone(),
            WAIT,
        ));
        let ops = Arc::new(StoreOps::new(Arc::clone(&host), Arc::clone(&link)));
        net.nodes
            .lock()
            .insert(peer(&signer), (Arc::clone(&host), Arc::clone(&ops)));
        Self {
            peer: peer(&signer),
            signer,
            data,
            clock,
            host,
            link,
            ops,
        }
    }

    /// This host holds `scene`'s room with `entries` in it.
    fn seat(&self, scene: &Scene, entries: &[&VerifiedEntry]) {
        seat(self.data.path(), "session", scene, entries);
    }

    fn sync(&self) -> &Arc<RoomSync> {
        self.ops.sync()
    }

    /// This host's agent writes an entry into its own feed.
    fn write(&self, room: &RoomId, kind: Kind, body: Value) -> VerifiedEntry {
        let mut made = None;
        self.host
            .with_room_mut(room, |store| {
                made = Some(store.append_local(
                    &self.signer,
                    Draft {
                        actor: Actor::Operator,
                        at_ms: 5,
                        kind,
                        body: body.clone(),
                    },
                )?);
                Ok(())
            })
            .expect("the entry is written");
        made.expect("written")
    }

    fn post(&self, room: &RoomId, words: &str) -> VerifiedEntry {
        self.write(room, Kind::Chat, text(words))
    }

    /// The valid posts of the room, in room order.
    fn chats(&self, room: &RoomId) -> Vec<String> {
        self.host
            .read_room(room, |store| {
                store
                    .projected()
                    .posts()
                    .iter()
                    .filter(|post| post.status == super::super::EntryStatus::Valid)
                    .map(|post| post.text.clone())
                    .collect()
            })
            .expect("the room is held")
    }

    fn held(&self, room: &RoomId) -> usize {
        self.host
            .read_room(room, |store| store.set().len())
            .expect("the room is held")
    }

    fn outcome(&self, room: &RoomId, entry: EntryHash, of: &PeerId) -> RecordOutcome {
        self.host
            .read_room(room, |store| {
                record_outcome(store.projected(), entry, of.clone())
            })
            .expect("the room is held")
    }

    fn member_permit(&self, room: RoomId, from: &PeerId) -> RoomPermit {
        RoomPermit {
            room,
            peer: from.clone(),
            scope: PermitScope::Member,
        }
    }
}

/// Create `scene`'s room in `data` and store `entries` in it.
fn seat(data: &Path, session: &str, scene: &Scene, entries: &[&VerifiedEntry]) {
    RoomStore::create(data, session, &scene.genesis).expect("room is created");
    let mut store = RoomStore::open_verified(data, &scene.room()).expect("room opens");
    for entry in entries {
        store.ingest((*entry).clone()).expect("entry is stored");
    }
}

/// Run a pass on each host, then every send it started, until nothing is left.
async fn settle(nodes: &[&Node]) {
    for _ in 0..10 {
        for node in nodes {
            node.sync().cycle().await;
            node.sync().settled().await;
        }
    }
}

/// Kira (creator), Mina and Joon, each holding the room, nobody having posted.
struct Trio {
    net: Arc<Net>,
    kira: Node,
    mina: Node,
    joon: Node,
    room: RoomId,
    scene: Scene,
}

fn trio() -> Trio {
    let net = Arc::new(Net::default());
    let mut scene = Scene::new();
    let (invite_mina, join_mina) = scene.admit(&signer(2), "Mina");
    let (invite_joon, join_joon) = scene.admit(&signer(3), "Joon");
    let entries = [&invite_mina, &join_mina, &invite_joon, &join_joon];
    let nodes = [Node::new(&net, 1), Node::new(&net, 2), Node::new(&net, 3)];
    for node in &nodes {
        node.seat(&scene, &entries);
    }
    let [kira, mina, joon] = nodes;
    Trio {
        net,
        kira,
        mina,
        joon,
        room: scene.room(),
        scene,
    }
}

// ── catch-up ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_member_that_was_away_pulls_exactly_what_it_missed_in_causal_order() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    rig.net.take_down(&joon.peer);

    // Three posts while Joon is away: Kira, then Mina having read Kira's, then Kira having
    // read Mina's.
    let first = kira.post(&room, "A1");
    settle(&[kira, mina]).await;
    let second = mina.post(&room, "B1");
    settle(&[kira, mina]).await;
    let third = kira.post(&room, "A2");
    settle(&[kira, mina]).await;
    assert_eq!(mina.chats(&room), ["A1", "B1", "A2"]);
    assert_eq!(rig.net.sent(&joon.peer, "entries").len(), 0);

    // Joon returns. What was owed to it is sent on the backoff.
    rig.net.bring_up(&joon.peer);
    for node in [kira, mina] {
        node.clock.advance(Duration::from_secs(61));
    }
    settle(&[kira, mina, joon]).await;

    let pages = rig.net.sent(&joon.peer, "entries");
    let pulled: Vec<EntryHash> = pages.into_iter().flatten().collect();
    assert_eq!(
        pulled,
        [first.hash(), second.hash(), third.hash()],
        "exactly the three it missed, each cause before its effect"
    );
    assert_eq!(joon.chats(&room), ["A1", "B1", "A2"]);
    assert_eq!(joon.held(&room), kira.held(&room));
}

#[tokio::test]
async fn two_members_whose_creator_is_down_serve_each_other() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    rig.net.take_down(&kira.peer);

    mina.post(&room, "from Mina");
    settle(&[mina, joon]).await;

    assert_eq!(joon.chats(&room), ["from Mina"]);
    assert_eq!(
        rig.net.count(&kira.peer, "pull"),
        0,
        "nobody asked the creator for anything"
    );
    joon.post(&room, "from Joon");
    settle(&[mina, joon]).await;
    assert_eq!(mina.chats(&room), ["from Mina", "from Joon"]);
}

#[tokio::test]
async fn a_pull_by_a_removed_member_is_refused_and_a_page_owed_to_one_is_not_sent() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    kira.post(&room, "before");
    kira.write(&room, Kind::Remove, remove_body(&joon.peer));
    settle(&[kira, mina]).await;
    kira.post(&room, "after");
    settle(&[kira, mina]).await;
    assert_eq!(
        rig.net.count(&joon.peer, "entries") + rig.net.count(&joon.peer, "push"),
        0,
        "no entry was sent to the removed member"
    );
    assert!(joon.chats(&room).is_empty());

    // Joon, which has not heard of it, asks Kira for history: the next frame is refused.
    let request = RoomRequest {
        version: 1,
        room,
        to: kira.peer.clone(),
        op: RoomOp::Pull(super::super::wire::Pull {
            feeds: Vec::new(),
            hashes: vec![rig.scene.genesis.hash()],
            max_objects: 8,
            max_bytes: 4_096,
        }),
    };
    let route = joon.link.route(&request).await.expect("Joon still routes");
    assert_eq!(
        joon.link.send(&route, request).await.expect("answered"),
        RoomReply::Refused(LinkRefusal::NotMember)
    );

    // A pull that was authorized an instant before the removal is answered with nothing: the
    // page is judged again when it is sent.
    let pull = super::super::wire::Pull {
        feeds: Vec::new(),
        hashes: vec![rig.scene.genesis.hash()],
        max_objects: 8,
        max_bytes: 4_096,
    };
    let reply = kira.sync().serve(room, 1, joon.peer.clone(), pull).await;
    kira.sync().settled().await;
    assert_eq!(reply, RoomReply::Accepted);
    assert_eq!(rig.net.count(&joon.peer, "entries"), 0);
}

#[tokio::test]
async fn the_outcome_of_a_post_goes_from_pending_to_stored_on_the_covering_statement() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    let post = kira.post(&room, "for the docs");
    assert_eq!(
        kira.outcome(&room, post.hash(), &mina.peer),
        RecordOutcome::Pending
    );

    settle(&[kira, mina, joon]).await;

    assert_eq!(
        kira.outcome(&room, post.hash(), &mina.peer),
        RecordOutcome::Stored
    );
    assert_eq!(
        kira.outcome(&room, post.hash(), &joon.peer),
        RecordOutcome::Stored
    );

    // Joon signs a refusal for it: that member's outcome is the refusal, whatever its
    // statement covers, and Mina's stays stored.
    joon.write(
        &room,
        Kind::Refused,
        RefusedBody {
            target: post.hash(),
            reason: RefusalReason::NotMember,
        }
        .to_value()
        .expect("refusal body"),
    );
    settle(&[kira, mina, joon]).await;
    assert_eq!(
        kira.outcome(&room, post.hash(), &joon.peer),
        RecordOutcome::Refused(RefusalReason::NotMember)
    );
    assert_eq!(
        kira.outcome(&room, post.hash(), &mina.peer),
        RecordOutcome::Stored
    );
}

#[tokio::test]
async fn a_forwarded_statement_is_credited_to_its_attester_never_to_the_forwarder() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    let post = kira.post(&room, "post");
    let refs = kira
        .host
        .read_room(&room, |store| store.head_refs())
        .expect("held");
    let joons = super::super::sign_heads(&joon.signer, room, refs, 50).expect("signs");
    let statement = ObjectBytes::statement(joons.as_bytes().to_vec()).expect("bytes");

    // Mina hands Kira the statement Joon signed.
    let announced = mina
        .link
        .announce_heads(room, 1, &kira.peer, statement)
        .await
        .expect("sent");
    assert!(matches!(announced, Announced::Sent(RoomReply::Accepted)));

    assert_eq!(
        kira.outcome(&room, post.hash(), &joon.peer),
        RecordOutcome::Stored
    );
    assert_eq!(
        kira.outcome(&room, post.hash(), &mina.peer),
        RecordOutcome::Pending,
        "the forwarder attested nothing"
    );
}

#[tokio::test]
async fn a_pull_whose_page_never_comes_is_asked_again_after_the_backoff() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    rig.net.withhold_pages(&mina.peer);
    kira.post(&room, "lost page");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(rig.net.count(&kira.peer, "pull"), 1);
    assert!(mina.chats(&room).is_empty());
    assert_eq!(
        mina.sync().next_delay(),
        Some(PAGE_WAIT),
        "the wait for the page is the only timer"
    );

    // The page never came: the pull is asked again after the backoff, not at once.
    mina.clock.advance(PAGE_WAIT);
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(rig.net.count(&kira.peer, "pull"), 1);
    assert_eq!(mina.sync().next_delay(), Some(Backoff::FIRST));
    mina.clock.advance(Backoff::FIRST);
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(rig.net.count(&kira.peer, "pull"), 2);

    // Lost again, the wait grows; when the page finally comes the catch-up ends.
    rig.net.release_pages(&mina.peer);
    mina.clock.advance(PAGE_WAIT);
    mina.sync().cycle().await;
    assert_eq!(mina.sync().next_delay(), Some(Backoff::FIRST * 2));
    mina.clock.advance(Backoff::FIRST * 2);
    settle(&[kira, mina]).await;
    assert_eq!(mina.chats(&room), ["lost page"]);
    assert_eq!(mina.sync().next_delay(), None, "nothing owed, no timer");
}

#[tokio::test]
async fn a_page_that_moves_nothing_while_behind_is_a_failed_pull_not_the_end() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    rig.net.withhold_pages(&mina.peer);
    let first = kira.post(&room, "P1");
    let second = kira.post(&room, "P2");
    kira.post(&room, "P3");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    mina.sync().cycle().await;
    mina.sync().settled().await;

    // While the page is on its way the first two arrive by push; the page itself, asked for
    // before, carries only those two. It moves nothing, and Mina is still behind Kira's
    // statement: Kira is quiet, so nothing else would remind Mina of the third.
    let pushed = RoomRequest {
        version: 1,
        room,
        to: mina.peer.clone(),
        op: RoomOp::Push {
            entries: [&first, &second]
                .iter()
                .map(|entry| ObjectBytes::entry(entry.bytes().to_vec()).expect("bytes"))
                .collect(),
        },
    };
    let permit = mina.member_permit(room, &kira.peer);
    assert_eq!(mina.ops.handle(permit, pushed).await, RoomReply::Accepted);
    let (permit, request) = page(
        mina,
        kira,
        room,
        [&first, &second]
            .iter()
            .map(|entry| ObjectBytes::entry(entry.bytes().to_vec()).expect("bytes"))
            .collect(),
        false,
    );
    assert_eq!(mina.ops.handle(permit, request).await, RoomReply::Accepted);
    assert_eq!(mina.chats(&room), ["P1", "P2"]);
    assert_eq!(
        mina.sync().next_delay(),
        Some(Backoff::FIRST),
        "still owed, on the backoff"
    );

    rig.net.release_pages(&mina.peer);
    mina.clock.advance(Backoff::FIRST);
    settle(&[kira, mina]).await;
    assert_eq!(mina.chats(&room), ["P1", "P2", "P3"]);
    assert_eq!(mina.sync().next_delay(), None);
}

#[tokio::test]
async fn a_member_that_withholds_an_entry_does_not_block_another_source() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    kira.post(&room, "P1");
    settle(&[kira, mina]).await;
    rig.net.withhold_pages(&joon.peer);

    // Both Kira and Mina name P1 to Joon, which asks one of them; that member sends back
    // something Joon already holds.
    joon.sync().cycle().await;
    joon.sync().settled().await;
    let withholder = rig.net.last_pull_target().expect("Joon asked a member");
    let (source, other) = if withholder == kira.peer {
        (kira, mina)
    } else {
        (mina, kira)
    };
    let genesis_bytes = ObjectBytes::entry(rig.scene.genesis.bytes().to_vec()).expect("bytes");
    let (permit, request) = page(joon, source, room, vec![genesis_bytes], false);
    assert_eq!(joon.ops.handle(permit, request).await, RoomReply::Accepted);
    assert!(joon.chats(&room).is_empty());
    assert_eq!(joon.sync().next_delay(), Some(Backoff::FIRST));
    let asked = rig.net.count(&source.peer, "pull");

    // It is in its backoff; the other member is asked at once, without any time passing.
    rig.net.release_pages(&joon.peer);
    joon.sync().cycle().await;
    joon.sync().settled().await;
    other.sync().settled().await;
    source.sync().settled().await;
    assert_eq!(rig.net.last_pull_target(), Some(other.peer.clone()));
    assert_eq!(
        rig.net.count(&source.peer, "pull"),
        asked,
        "not asked again yet"
    );
    assert_eq!(joon.chats(&room), ["P1"]);
}

#[tokio::test]
async fn a_statement_refused_as_not_admitted_is_tried_again() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    rig.net.refuse_next_as_not_admitted(&mina.peer);
    kira.post(&room, "first");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(rig.net.count(&mina.peer, "heads"), 1);
    assert_eq!(
        kira.sync().next_delay(),
        Some(Backoff::FIRST),
        "the refusal is not an answer: the statement is still owed"
    );

    kira.clock.advance(Backoff::FIRST);
    settle(&[kira, mina]).await;

    assert_eq!(mina.chats(&room), ["first"]);
    assert_eq!(kira.sync().next_delay(), None);
}

// ── hostile pages ────────────────────────────────────────────────────────────────────────────

/// Kira posts `words` and Mina asks for it; the page that answers is lost on the way, so Mina
/// waits for a page it asked for.
async fn armed(rig: &Trio, words: &str) {
    rig.net.withhold_pages(&rig.mina.peer);
    rig.kira.post(&rig.room, words);
    rig.kira.sync().cycle().await;
    rig.kira.sync().settled().await;
    rig.mina.sync().cycle().await;
    rig.mina.sync().settled().await;
}

fn page(
    mina: &Node,
    from: &Node,
    room: RoomId,
    entries: Vec<ObjectBytes>,
    more: bool,
) -> (RoomPermit, RoomRequest) {
    (
        mina.member_permit(room, &from.peer),
        RoomRequest {
            version: 1,
            room,
            to: mina.peer.clone(),
            op: RoomOp::Entries { entries, more },
        },
    )
}

#[tokio::test]
async fn hostile_pages_cost_a_bounded_amount_and_change_nothing() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    let genesis_bytes = ObjectBytes::entry(rig.scene.genesis.bytes().to_vec()).expect("bytes");

    // A page nobody asked for stores nothing.
    let held = mina.held(&room);
    let (permit, request) = page(mina, kira, room, vec![genesis_bytes.clone()], true);
    assert_eq!(
        mina.ops.handle(permit, request).await,
        RoomReply::Refused(LinkRefusal::NotAuthorized)
    );

    // An entry of another room.
    armed(&rig, "one").await;
    let mut elsewhere = Chain::creator(signer(1), &genesis(&signer(1), 99));
    let foreign = elsewhere.say(&[], "of another room");
    let (permit, request) = page(
        mina,
        kira,
        room,
        vec![ObjectBytes::entry(foreign.bytes().to_vec()).expect("bytes")],
        false,
    );
    assert_eq!(
        mina.ops.handle(permit, request).await,
        RoomReply::Refused(LinkRefusal::Malformed)
    );
    assert_eq!(mina.held(&room), held);
    let pulls = rig.net.count(&kira.peer, "pull");
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(
        rig.net.count(&kira.peer, "pull"),
        pulls,
        "a refused page is a failed pull: asked again on the backoff, not at once"
    );

    // A good entry beside a tampered one: the page takes none of it with it.
    armed(&rig, "two").await;
    let real = kira
        .host
        .read_room(&room, |store| {
            store
                .feed(&FeedKey::creator(kira.peer.clone(), &room))
                .last()
                .cloned()
        })
        .expect("held")
        .expect("a head");
    let mut bad = real.bytes().to_vec();
    let middle = bad.len() / 2;
    bad[middle] ^= 1;
    let (permit, request) = page(
        mina,
        kira,
        room,
        vec![
            ObjectBytes::entry(real.bytes().to_vec()).expect("bytes"),
            ObjectBytes::entry(bad).expect("bytes"),
        ],
        false,
    );
    assert_eq!(
        mina.ops.handle(permit, request).await,
        RoomReply::Refused(LinkRefusal::Malformed)
    );
    assert_eq!(mina.held(&room), held, "nothing of the page was stored");

    // A page of entries already held, claiming more without end: no progress while still
    // behind, so it is a failed pull on the backoff; nothing asks for another at once.
    armed(&rig, "three").await;
    let pulls = rig.net.count(&kira.peer, "pull");
    let (permit, request) = page(mina, kira, room, vec![genesis_bytes.clone()], true);
    assert_eq!(mina.ops.handle(permit, request).await, RoomReply::Accepted);
    for _ in 0..50 {
        let (permit, request) = page(mina, kira, room, vec![genesis_bytes.clone()], true);
        assert_eq!(
            mina.ops.handle(permit, request).await,
            RoomReply::Refused(LinkRefusal::NotAuthorized),
            "the endless page has no pull to answer"
        );
    }
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(rig.net.count(&kira.peer, "pull"), pulls);
    assert_eq!(mina.held(&room), held);

    // An entry above the bound cannot even be framed.
    assert!(ObjectBytes::entry(vec![b'x'; MAX_ENTRY_BYTES + 1]).is_err());
}

// ── what a statement is worth ────────────────────────────────────────────────────────────────

fn head_of(scene: &Scene, entry: &VerifiedEntry) -> HeadRef {
    HeadRef {
        author: scene.kira.peer(),
        membership: *scene.room().as_hash(),
        seq: entry.entry().seq,
        entry: entry.hash(),
    }
}

fn statement(who: &AgentSigner, scene: &Scene, refs: Vec<HeadRef>, at_ms: u64) -> VerifiedHeads {
    verify_heads(
        sign_heads(who, scene.room(), refs, at_ms)
            .expect("signs")
            .as_bytes(),
    )
    .expect("verifies")
}

#[test]
fn an_old_statement_and_a_far_future_clock_change_nothing_wrong() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let one = scene.kira.say(&[], "one");
    let two = scene.kira.say(&[], "two");
    let three = scene.kira.say(&[], "three");
    let data = tempfile::tempdir().expect("temp dir");
    seat(
        data.path(),
        "session",
        &scene,
        &[&invite, &join, &one, &two, &three],
    );
    let mut store = RoomStore::open_verified(data.path(), &scene.room()).expect("opens");
    let far = u64::MAX / 2;

    // A statement signed with a far-future clock is worth its positions: the later position
    // of the next statement still replaces it.
    assert!(
        store
            .record_heads(statement(&mina, &scene, vec![head_of(&scene, &one)], far))
            .expect("kept")
    );
    assert!(
        store
            .record_heads(statement(&mina, &scene, vec![head_of(&scene, &three)], 20))
            .expect("kept"),
        "a higher position wins over a later clock"
    );
    let stored = |store: &RoomStore| record_outcome(store.projected(), three.hash(), peer(&mina));
    assert_eq!(stored(&store), RecordOutcome::Stored);

    // An older statement, however it is dated, changes nothing: what was attested stays.
    for at in [30, far, u64::MAX] {
        assert!(
            !store
                .record_heads(statement(&mina, &scene, vec![head_of(&scene, &one)], at))
                .expect("judged"),
            "an older position is not kept"
        );
    }
    assert!(
        !store
            .record_heads(statement(&mina, &scene, Vec::new(), far))
            .expect("judged")
    );
    assert_eq!(stored(&store), RecordOutcome::Stored);
    assert_eq!(
        store
            .set()
            .heads()
            .filter(|held| *held.attester() == peer(&mina))
            .count(),
        1,
        "one statement per member"
    );
    drop(store);
    let reopened = RoomStore::open_verified(data.path(), &scene.room()).expect("reopens");
    assert_eq!(stored(&reopened), RecordOutcome::Stored);
}

#[test]
fn statements_are_ranked_by_position_in_every_arrival_order() {
    let mut scene = Scene::new();
    let one = scene.kira.say(&[], "one");
    let two = scene.kira.say(&[], "two");
    let three = scene.kira.say(&[], "three");
    let mina = signer(2);
    // The later positions carry the earlier clocks.
    let statements = [
        statement(&mina, &scene, vec![head_of(&scene, &one)], 300),
        statement(&mina, &scene, vec![head_of(&scene, &two)], 200),
        statement(&mina, &scene, vec![head_of(&scene, &three)], 100),
    ];
    for order in permutations(&statements) {
        let mut set = set_of(&scene.genesis, &[]);
        for held in order {
            set.insert_heads(held).expect("same room");
        }
        let kept: Vec<_> = set.heads().collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].refs(), [head_of(&scene, &three)]);
    }
}

#[test]
fn statements_that_name_incomparable_positions_are_kept_up_to_a_bound() {
    let scene = Scene::new();
    let mina = signer(2);
    // Five different entries at one position of one feed: a fork no statement reaches.
    let forks: Vec<VerifiedEntry> = (0..=MAX_STATEMENTS_PER_ATTESTER)
        .map(|n| {
            scene
                .kira
                .build(&[], Kind::Chat, text(&format!("fork {n}")))
        })
        .collect();
    let mut set = set_of(&scene.genesis, &[]);
    let mut kept = 0;
    for fork in &forks {
        if set
            .insert_heads(statement(&mina, &scene, vec![head_of(&scene, fork)], 5))
            .expect("same room")
        {
            kept += 1;
        }
    }
    assert_eq!(kept, MAX_STATEMENTS_PER_ATTESTER);
    assert_eq!(set.heads().count(), MAX_STATEMENTS_PER_ATTESTER);
}

#[test]
fn covering_follows_the_chain_by_hash_through_a_fork() {
    let mut scene = Scene::new();
    let on_chain = scene.kira.build(&[], Kind::Chat, text("on the chain"));
    let other_branch = scene.kira.build(&[], Kind::Chat, text("the other branch"));
    scene.kira.adopt(&on_chain);
    let above = scene.kira.say(&[], "above the fork");
    let set = set_of(&scene.genesis, &[&on_chain, &other_branch, &above]);
    let mina = signer(2);
    let heads = statement(&mina, &scene, vec![head_of(&scene, &above)], 5);

    assert!(covering(&heads, &set, on_chain.hash()));
    assert!(covering(&heads, &set, above.hash()));
    assert!(covering(&heads, &set, scene.genesis.hash()));
    assert!(
        !covering(&heads, &set, other_branch.hash()),
        "the other branch of the fork is not on the attested chain"
    );
    let unheld = EntryHash::from_hash(Hash32::of(b"nowhere"));
    assert!(!covering(&heads, &set, unheld));
    let lower = statement(&mina, &scene, vec![head_of(&scene, &on_chain)], 5);
    assert!(
        !covering(&lower, &set, above.hash()),
        "a head below the entry covers nothing"
    );
}

// ── what wakes the exchange ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn nothing_is_scheduled_unless_a_statement_is_owed_and_a_failure_is_retried_on_the_backoff() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    assert_eq!(
        kira.sync().next_delay(),
        None,
        "nothing is owed before anything is done"
    );

    // Everybody reachable: the exchange ends and with it every timer.
    kira.post(&room, "one");
    settle(&[kira, mina, joon]).await;
    for node in [kira, mina, joon] {
        assert_eq!(node.sync().next_delay(), None, "no loop without work");
    }
    let frames = rig.net.frames.lock().len();
    settle(&[kira, mina, joon]).await;
    assert_eq!(
        rig.net.frames.lock().len(),
        frames,
        "a settled room sends nothing more"
    );

    // Joon is gone: the statement owed to it is retried after 1 s, then 2 s.
    rig.net.take_down(&joon.peer);
    kira.post(&room, "two");
    settle(&[kira, mina]).await;
    let sent = rig.net.count(&joon.peer, "heads");
    assert_eq!(kira.sync().next_delay(), Some(Backoff::FIRST));
    settle(&[kira, mina]).await;
    assert_eq!(rig.net.count(&joon.peer, "heads"), sent, "not due yet");
    kira.clock.advance(Backoff::FIRST);
    settle(&[kira, mina]).await;
    assert_eq!(rig.net.count(&joon.peer, "heads"), sent + 1);
    assert_eq!(kira.sync().next_delay(), Some(Backoff::FIRST * 2));

    // A frame from Joon proves it is reachable: what waited on the backoff is due at once.
    rig.net.bring_up(&joon.peer);
    let reply = kira
        .ops
        .handle(
            kira.member_permit(room, &joon.peer),
            RoomRequest {
                version: 1,
                room,
                to: kira.peer.clone(),
                op: RoomOp::Push {
                    entries: Vec::new(),
                },
            },
        )
        .await;
    assert_eq!(reply, RoomReply::Accepted);
    settle(&[kira, mina, joon]).await;
    assert_eq!(joon.chats(&room), ["one", "two"]);
    assert_eq!(kira.sync().next_delay(), None);
}

#[tokio::test]
async fn rooms_off_nothing_is_signed_or_sent() {
    let rig = trio();
    let (kira, joon, room) = (&rig.kira, &rig.joon, rig.room);
    kira.post(&room, "one");
    let mut off = AppConfig::default();
    off.rooms.enabled = false;
    kira.host.config.store(Arc::new(off));

    kira.sync().cycle().await;
    kira.sync().settled().await;

    assert_eq!(rig.net.any_frame_to(&joon.peer), 0);
    assert_eq!(kira.sync().next_delay(), None);
}

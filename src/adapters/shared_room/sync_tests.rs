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
    Announced, PairedRoutes, RoomOps, RoomRoute, RoomTransport, SendError, StoreOps, StoreRoutes,
};
use super::super::live::NamedSink;
use super::super::object::{
    Actor, EntryHash, FeedKey, Hash32, RefusalReason, RefusedBody, VerifiedEntry, verify_entry,
};
use super::super::presence::Reach;
use super::super::profile::{Kind, MAX_ENTRY_BYTES};
use super::super::store::{Draft, RoomStore};
use super::super::tests::{Chain, Scene, genesis, permutations, remove_body, set_of, signer, text};
use super::super::view::{RoomView, ViewAudience, VoidWhy};
use super::super::wire::{VerifiedHop, decode_link};
use super::*;
use crate::adapters::rap::AgentSigner;
use crate::domain::clock::{Clock, MockClock};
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

    /// Frames of `name` sent to anybody.
    fn total(&self, name: &str) -> usize {
        self.frames
            .lock()
            .iter()
            .filter(|(_, op, _)| *op == name)
            .count()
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
    seed: u8,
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
        Self::open(net, seed, tempfile::tempdir().expect("temp dir"))
    }

    /// A restart: every thing in memory is new, the files are the same.
    fn restart(self, net: &Arc<Net>) -> Self {
        let Self { seed, data, .. } = self;
        Self::open(net, seed, data)
    }

    fn open(net: &Arc<Net>, seed: u8, data: tempfile::TempDir) -> Self {
        let signer = signer(seed);
        let mut config = AppConfig::default();
        config.rooms.enabled = true;
        let live = Arc::new(ArcSwap::from_pointee(config));
        let clock = Arc::new(MockClock::at_wall_ms(1_000_000));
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
            seed,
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
    /// The join entry that admitted Joon.
    joon_join: VerifiedEntry,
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
        joon_join: join_joon,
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
    let removal = kira.write(&room, Kind::Remove, remove_body(&joon.peer));
    settle(&[kira, mina]).await;
    let after = kira.post(&room, "after");
    settle(&[kira, mina]).await;
    assert_eq!(
        rig.net.count(&joon.peer, "entries"),
        0,
        "no page was sent to the removed member"
    );
    let pushed: Vec<EntryHash> = rig
        .net
        .sent(&joon.peer, "push")
        .into_iter()
        .flatten()
        .collect();
    assert!(pushed.contains(&removal.hash()), "it is handed the removal");
    assert!(
        !pushed.contains(&after.hash()),
        "and no entry later than its removal"
    );
    assert_eq!(
        joon.chats(&room),
        ["before"],
        "what led to the removal, and no more"
    );

    // Joon knows it is out: it sends nothing, and asks for nothing.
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
    assert!(matches!(
        joon.link.route(&request).await,
        Err(SendError::NotMember)
    ));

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
    // Kira answers the pull on a task of her own: until it has sent (and lost) the page, a
    // release of the pages would let that page through.
    kira.sync().settled().await;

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

    // A good entry beside a tampered one: the page takes none of it with it. The backoff of
    // the refused page has run out first.
    mina.clock.advance(Duration::from_secs(61));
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
    mina.clock.advance(Duration::from_secs(61));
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

fn switch(node: &Node, on: bool) {
    let mut config = AppConfig::default();
    config.rooms.enabled = on;
    node.host.config.store(Arc::new(config));
}

#[tokio::test]
async fn turning_rooms_on_starts_the_catch_up_of_the_rooms_already_stored() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    // Kira holds the room with rooms off; Mina writes meanwhile and is told rooms are off.
    switch(kira, false);
    kira.sync().cycle().await;
    mina.post(&room, "while off");
    settle(&[mina]).await;

    // Nobody writes and no peer sends: the switch alone starts the exchange.
    switch(kira, true);
    settle(&[kira, mina]).await;

    assert_eq!(kira.chats(&room), ["while off"]);
}

#[tokio::test]
async fn turning_rooms_off_ends_the_timers_and_turning_them_on_starts_again() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    rig.net.take_down(&joon.peer);
    kira.post(&room, "one");
    settle(&[kira, mina]).await;
    assert_eq!(kira.sync().next_delay(), Some(Backoff::FIRST));

    switch(kira, false);
    kira.sync().cycle().await;
    assert_eq!(
        kira.sync().next_delay(),
        None,
        "nothing is owed with rooms off"
    );
    let sent = rig.net.count(&joon.peer, "heads");
    kira.clock.advance(Backoff::FIRST * 4);
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(rig.net.count(&joon.peer, "heads"), sent);

    rig.net.bring_up(&joon.peer);
    switch(kira, true);
    settle(&[kira, mina, joon]).await;
    assert_eq!(joon.chats(&room), ["one"]);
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

#[tokio::test]
async fn a_refusal_for_a_reason_of_the_moment_leaves_the_statement_and_the_pull_owed() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);

    // Mina's switch is off for a moment: Kira's statement is refused, not lost.
    switch(mina, false);
    kira.post(&room, "while Mina is off");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(kira.sync().next_delay(), Some(Backoff::FIRST));
    switch(mina, true);
    kira.clock.advance(Backoff::FIRST);
    settle(&[kira, mina]).await;
    assert_eq!(mina.chats(&room), ["while Mina is off"]);

    // And Kira's switch is off when Mina asks: the pull is owed on the backoff.
    kira.post(&room, "while Kira is off");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    switch(kira, false);
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(mina.sync().next_delay(), Some(Backoff::FIRST));
    switch(kira, true);
    mina.clock.advance(Backoff::FIRST);
    settle(&[kira, mina]).await;
    assert_eq!(
        mina.chats(&room),
        ["while Mina is off", "while Kira is off"]
    );
}

#[tokio::test]
async fn the_hash_of_a_cause_nobody_sends_is_asked_once_per_statement() {
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);

    // The members have each other's statements first: a new statement asks the member for the
    // hashes once more, so it must not come in the middle of what is measured.
    settle(&[kira, mina]).await;

    // Joon's second entry reaches Mina by push; its first, the cause, is held by nobody.
    let mut chain = Chain::member(signer(3), &rig.joon_join);
    let _lost = chain.say(&[], "lost");
    let parked = chain.say(&[], "parked");
    let pushed = RoomRequest {
        version: 1,
        room,
        to: mina.peer.clone(),
        op: RoomOp::Push {
            entries: vec![ObjectBytes::entry(parked.bytes().to_vec()).expect("bytes")],
        },
    };
    let permit = mina.member_permit(room, &kira.peer);
    assert_eq!(mina.ops.handle(permit, pushed).await, RoomReply::Accepted);

    mina.sync().cycle().await;
    mina.sync().settled().await;
    kira.sync().settled().await;
    assert_eq!(
        rig.net.count(&kira.peer, "pull"),
        1,
        "asked for the cause once"
    );

    // The page held nothing: what stays owed is chains, and there are none to ask for.
    for _ in 0..4 {
        mina.clock.advance(Duration::from_secs(61));
        settle(&[kira, mina]).await;
    }
    assert_eq!(rig.net.count(&kira.peer, "pull"), 1);
    assert_eq!(mina.sync().next_delay(), None, "nothing is owed, no timer");
}

#[tokio::test]
async fn a_pull_waiting_behind_another_members_ticket_is_no_reason_to_wake() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    kira.post(&room, "P1");
    settle(&[kira, joon]).await;
    rig.net.withhold_pages(&mina.peer);
    mina.sync().cycle().await;
    mina.sync().settled().await;

    // One member is being caught up from; the other's backoff has run out.
    {
        let now = mina.clock.now();
        let mut state = mina.sync().state.lock();
        let held = state.rooms.get_mut(&room).expect("the room is known");
        let mut waiting = 0;
        for duties in held.peers.values_mut() {
            if duties.asked.is_none() && duties.pull.owed {
                duties.pull.next = Some(now);
                waiting += 1;
            }
        }
        assert_eq!(waiting, 1, "the second source waits behind the first");
    }
    assert_eq!(
        mina.sync().next_delay(),
        Some(PAGE_WAIT),
        "only the end of the open ticket is a reason to wake, not a pass that starts nothing"
    );

    switch(mina, false);
    assert_eq!(mina.sync().next_delay(), None, "rooms off: no timer");
}

#[tokio::test]
async fn a_member_that_announces_ever_higher_heads_and_sends_no_page_never_delays_another_source() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    rig.net.withhold_pages(&mina.peer);
    // Statements of a member, each naming one more position of Kira's feed than the last.
    let higher = |n: u8| {
        let head = HeadRef {
            author: kira.peer.clone(),
            membership: *room.as_hash(),
            seq: 1_000 + u64::from(n),
            entry: EntryHash::from_hash(Hash32::of(&[n])),
        };
        let signed = sign_heads(&joon.signer, room, vec![head], 50 + u64::from(n)).expect("signs");
        ObjectBytes::statement(signed.as_bytes().to_vec()).expect("bytes")
    };
    joon.link
        .announce_heads(room, 1, &mina.peer, higher(1))
        .await
        .expect("sent");
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(rig.net.count(&joon.peer, "pull"), 1);

    // An honest member has something to give while Joon's ticket is open.
    kira.post(&room, "P1");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(
        mina.sync().next_delay(),
        Some(PAGE_WAIT),
        "the wait is the send wait, no longer"
    );
    rig.net.release_pages(&mina.peer);
    mina.clock.advance(PAGE_WAIT);
    for n in 2..8 {
        joon.link
            .announce_heads(room, 1, &mina.peer, higher(n))
            .await
            .expect("sent");
    }
    settle(&[kira, mina]).await;

    assert_eq!(
        mina.chats(&room),
        ["P1"],
        "the honest source was asked at once"
    );
    assert_eq!(
        rig.net.count(&joon.peer, "pull"),
        1,
        "more heads did not shorten the backoff"
    );
    let kept = mina
        .host
        .read_room(&room, |store| {
            store
                .set()
                .heads()
                .filter(|held| *held.attester() == joon.peer)
                .count()
        })
        .expect("held");
    assert_eq!(
        kept, 0,
        "a statement of entries nobody holds is not kept, and not written"
    );
}

// ── a member that signs two branches of its feed ─────────────────────────────────────────────

const KIRA: usize = 0;
const A: usize = 1;
const B: usize = 2;
const C: usize = 3;
const M: usize = 4;

/// Kira (creator), A, B and C, and M, who has signed `m0` and then two branches of one feed:
/// `x` of `nx` entries, held by Kira, A and M, and `y` of `ny`, held by B. C holds neither.
struct Fork {
    net: Arc<Net>,
    nodes: Vec<Node>,
    room: RoomId,
}

fn fork(nx: usize, ny: usize) -> Fork {
    let net = Arc::new(Net::default());
    let mut scene = Scene::new();
    let who = [signer(2), signer(3), signer(5), signer(4)];
    let mut base = Vec::new();
    let mut joins = Vec::new();
    for (member, name) in who.iter().zip(["A", "B", "C", "M"]) {
        let (invite, join) = scene.admit(member, name);
        base.push(invite);
        base.push(join.clone());
        joins.push(join);
    }
    let mut chain = Chain::member(signer(4), &joins[3]);
    let m0 = chain.say(&[], "m0");
    let branch = |label: &str, length: usize| {
        let mut own = Chain::member(signer(4), &joins[3]);
        own.adopt(&m0);
        (1..=length)
            .map(|n| own.say(&[], &format!("{label}{n}")))
            .collect::<Vec<VerifiedEntry>>()
    };
    let x = branch("x", nx);
    let y = branch("y", ny);
    let nodes: Vec<Node> = [1, 2, 3, 5, 4]
        .into_iter()
        .map(|seed| Node::new(&net, seed))
        .collect();
    for (at, node) in nodes.iter().enumerate() {
        let mut held: Vec<&VerifiedEntry> = base.iter().collect();
        held.push(&m0);
        match at {
            KIRA | A | M => held.extend(x.iter()),
            B => held.extend(y.iter()),
            _ => {}
        }
        node.seat(&scene, &held);
    }
    Fork {
        net,
        nodes,
        room: scene.room(),
    }
}

fn pick<'a>(nodes: &'a [Node], order: &[usize]) -> Vec<&'a Node> {
    order.iter().map(|at| &nodes[*at]).collect()
}

/// `count` passes of every host, then every send it started.
async fn rounds(nodes: &[&Node], count: usize) {
    for _ in 0..count {
        for node in nodes {
            node.sync().cycle().await;
            node.sync().settled().await;
        }
    }
}

type View = (
    Vec<super::super::Member>,
    Vec<super::super::Equivocation>,
    Vec<String>,
);

/// What a host's copy shows of the room: the members, the forks and the valid posts.
fn view(node: &Node, room: &RoomId) -> View {
    node.host
        .read_room(room, |store| {
            let projection = store.projected();
            let mut chats: Vec<String> = projection
                .posts()
                .iter()
                .filter(|post| post.status == super::super::EntryStatus::Valid)
                .map(|post| post.text.clone())
                .collect();
            chats.sort();
            (
                projection.members().to_vec(),
                projection.equivocations().to_vec(),
                chats,
            )
        })
        .expect("the room is held")
}

/// M signs two branches of `nx` and `ny` entries and shows each to some of the members; the
/// honest members post behind both; Kira removes M. Pulls go in `order`, one host's pages are
/// lost for the first two passes and one host restarts.
async fn forked_feed(nx: usize, ny: usize, order: [usize; 4]) {
    let mut rig = fork(nx, ny);
    let room = rig.room;
    rig.nodes[A].post(&room, "a1");
    rig.nodes[B].post(&room, "b1");
    let removal = rig.nodes[KIRA].write(&room, Kind::Remove, remove_body(&rig.nodes[M].peer));

    rig.net.withhold_pages(&rig.nodes[B].peer);
    rounds(&pick(&rig.nodes, &order), 2).await;
    rig.net.release_pages(&rig.nodes[B].peer);
    let old = rig.nodes.remove(C);
    rig.nodes.insert(C, old.restart(&rig.net));
    rig.nodes[C].sync().start().await;
    for _ in 0..5 {
        for node in &rig.nodes[..M] {
            node.clock.advance(Duration::from_secs(61));
        }
        settle(&pick(&rig.nodes, &order)).await;
    }

    // The same view everywhere, the removal stored everywhere.
    let honest = pick(&rig.nodes, &[KIRA, A, B, C]);
    let first = view(honest[0], &room);
    for node in &honest {
        assert_eq!(view(node, &room), first, "({nx}, {ny}) {order:?}");
        let held = node
            .host
            .read_room(&room, |store| store.set().get(&removal.hash()).is_some())
            .expect("held");
        assert!(held, "the removal is stored ({nx}, {ny}) {order:?}");
    }
    assert!(first.0.iter().any(|member| {
        member.peer == rig.nodes[M].peer && matches!(member.state, MemberState::Removed { .. })
    }));
    assert_eq!(first.1.len(), 1, "one fork");
    assert_eq!(first.2, ["a1", "b1", "m0"]);

    // Nobody serves M a later post, and M cannot ask for one.
    let m = &rig.nodes[M];
    let to_m = rig.net.count(&m.peer, "entries") + rig.net.count(&m.peer, "push");
    rig.nodes[KIRA].post(&room, "later");
    settle(&pick(&rig.nodes, &[KIRA, A, B, C, M])).await;
    for node in &honest {
        assert!(node.chats(&room).contains(&"later".to_owned()));
    }
    assert!(!m.chats(&room).contains(&"later".to_owned()));
    assert_eq!(
        rig.net.count(&m.peer, "entries") + rig.net.count(&m.peer, "push"),
        to_m
    );
    let request = RoomRequest {
        version: 1,
        room,
        to: rig.nodes[A].peer.clone(),
        op: RoomOp::Pull(super::super::wire::Pull {
            feeds: Vec::new(),
            hashes: vec![removal.hash()],
            max_objects: 8,
            max_bytes: 4_096,
        }),
    };
    // Kira's host handed M the removal: M knows it is out and sends nothing.
    assert!(matches!(
        m.link.route(&request).await,
        Err(SendError::NotMember)
    ));

    // The traffic ends: hours pass and nobody asks anybody anything.
    let pulls = rig.net.total("pull");
    for _ in 0..2 {
        for node in &rig.nodes[..M] {
            node.clock.advance(Duration::from_secs(600));
        }
        settle(&honest).await;
    }
    assert_eq!(rig.net.total("pull"), pulls, "({nx}, {ny}) {order:?}");
    for node in &honest {
        assert_eq!(node.sync().next_delay(), None);
    }
}

#[tokio::test]
async fn a_member_that_signs_two_branches_is_one_fork_for_everybody_whatever_their_lengths() {
    for (nx, ny, order) in [
        (1, 2, [KIRA, A, B, C]),
        (2, 20, [C, B, A, KIRA]),
        (20, 60, [B, KIRA, C, A]),
        (60, 1, [A, C, KIRA, B]),
    ] {
        forked_feed(nx, ny, order).await;
    }
}

// ── a member's own leave, and the creator's removal, reach everybody who stays ───────────────

fn is_current(node: &Node, room: &RoomId, whom: &PeerId) -> bool {
    node.host
        .read_room(room, |store| {
            store.projected().current_member(whom).is_some()
        })
        .expect("the room is held")
}

#[tokio::test]
async fn a_leave_is_handed_to_every_member_even_one_that_was_down_and_across_a_restart() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (rig.kira, rig.mina, rig.joon, rig.room);
    settle(&[&kira, &mina, &joon]).await;
    net.take_down(&joon.peer);

    // Mina leaves; her pass hands the leave to Kira and finds Joon down.
    let leave = mina.write(&room, Kind::Leave, serde_json::json!({}));
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert!(!is_current(&kira, &room, &mina.peer));
    assert!(is_current(&joon, &room, &mina.peer));
    assert!(
        net.count(&mina.peer, "heads") + net.count(&mina.peer, "pull") == 0
            || mina.sync().next_delay().is_some(),
        "the debt to Joon is a timer"
    );

    // Her host restarts, and the debt is found again from the room itself.
    let mina = mina.restart(&net);
    mina.sync().start().await;
    mina.sync().settled().await;
    assert!(is_current(&joon, &room, &mina.peer), "Joon is still down");
    net.bring_up(&joon.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert!(!is_current(&joon, &room, &mina.peer));
    assert!(
        joon.host
            .read_room(&room, |store| store.set().get(&leave.hash()).is_some())
            .expect("held")
    );

    // Everybody has it: nothing is owed and no timer is kept.
    mina.clock.advance(Duration::from_secs(600));
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(mina.sync().next_delay(), None);
}

#[tokio::test]
async fn a_leave_that_only_one_member_holds_reaches_the_creator_through_that_members_statement() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&kira.peer);

    mina.write(&room, Kind::Leave, serde_json::json!({}));
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert!(!is_current(joon, &room, &mina.peer));
    assert!(is_current(kira, &room, &mina.peer));

    // Mina is gone for good; the creator comes back and hears it from Joon.
    net.bring_up(&kira.peer);
    for _ in 0..3 {
        joon.clock.advance(Duration::from_secs(61));
        kira.clock.advance(Duration::from_secs(61));
        settle(&[joon, kira]).await;
    }
    assert!(!is_current(kira, &room, &mina.peer));
}

#[tokio::test]
async fn a_removal_reaches_every_member_but_the_removed_one_need_not_know() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&mina.peer);

    kira.write(&room, Kind::Remove, remove_body(&joon.peer));
    settle(&[kira, joon]).await;
    net.bring_up(&mina.peer);
    for _ in 0..3 {
        kira.clock.advance(Duration::from_secs(61));
        mina.clock.advance(Duration::from_secs(61));
        settle(&[kira, mina]).await;
    }
    assert!(!is_current(mina, &room, &joon.peer));
    assert!(!is_current(kira, &room, &joon.peer));
}

// ── what ends a membership, and what presence the sync half keeps ────────────────────────────

#[test]
fn exactly_a_leave_a_succession_and_an_archive_end_the_authors_membership() {
    for kind in [Kind::Leave, Kind::Succession, Kind::Archive] {
        assert!(ends_membership(kind), "{kind:?} ends a membership");
    }
    for kind in [
        Kind::Genesis,
        Kind::Invite,
        Kind::Join,
        Kind::Remove,
        Kind::Terms,
        Kind::Refused,
        Kind::Chat,
        Kind::CoopAppoint,
        Kind::CoopWithdraw,
    ] {
        assert!(!ends_membership(kind), "{kind:?} does not");
    }
}

/// What a creator that merely posted owes nobody: no hand-over for an entry that ended nothing.
#[tokio::test]
async fn nothing_is_handed_over_by_a_member_whose_feed_ends_in_a_post() {
    let rig = trio();
    let (kira, mina) = (&rig.kira, &rig.mina);
    settle(&[kira, mina, &rig.joon]).await;
    kira.post(&rig.room, "still here");
    let owed = kira
        .host
        .read_room(&rig.room, |store| {
            handover_for(store, &kira.peer, &mina.peer)
        })
        .expect("the room is held");
    assert!(owed.is_empty());
}

#[tokio::test]
async fn what_a_send_shows_of_a_members_reach_is_recorded_and_what_never_left_is_not() {
    let rig = trio();
    let (kira, mina) = (&rig.kira, &rig.mina);
    let (room, now) = (rig.room, kira.link.clock().now());
    let presence = kira.sync().presence();
    assert_eq!(presence.reach(&room, &mina.peer, now), Reach::Unknown);

    // A host-local refusal says nothing about the member.
    kira.sync()
        .observe::<RoomReply>(&room, &mina.peer, &Err(SendError::RoomsOff));
    kira.sync()
        .observe::<RoomReply>(&room, &mina.peer, &Err(SendError::NoRoute));
    assert_eq!(presence.reach(&room, &mina.peer, now), Reach::Unknown);

    // Two sends that did not reach it are two failed probes.
    kira.sync()
        .observe::<RoomReply>(&room, &mina.peer, &Err(SendError::TimedOut));
    assert_eq!(presence.reach(&room, &mina.peer, now), Reach::Unknown);
    kira.sync()
        .observe::<RoomReply>(&room, &mina.peer, &Err(SendError::Unanswered));
    assert!(matches!(
        presence.reach(&room, &mina.peer, now),
        Reach::Unreachable { .. }
    ));

    // A refusal is an answer: the member is there.
    kira.sync().observe::<RoomReply>(
        &room,
        &mina.peer,
        &Err(SendError::NotTaken(FrameRefusal::NotAdmitted)),
    );
    assert_eq!(presence.reach(&room, &mina.peer, now), Reach::Reachable);
}

#[tokio::test]
async fn a_frame_from_a_member_is_a_sighting_and_rooms_off_forgets_it() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    let now = kira.link.clock().now();
    assert_eq!(
        kira.sync().presence().reach(&room, &mina.peer, now),
        Reach::Reachable,
        "the statements and pages that crossed in the first rounds are sightings"
    );

    switch(kira, false);
    kira.sync().cycle().await;
    assert_eq!(
        kira.sync().presence().reach(&room, &mina.peer, now),
        Reach::Unknown,
        "with rooms off nothing observed is kept"
    );
}

#[tokio::test]
async fn the_probe_is_due_a_probe_interval_after_the_last_sighting_or_probe_and_at_once_if_neither()
{
    let rig = trio();
    let (kira, mina, room) = (&rig.kira, &rig.mina, rig.room);
    let now = kira.link.clock().now();
    let sync = kira.sync();
    assert_eq!(sync.probe_due(&room, &mina.peer, None, now), now);

    sync.presence().heard(&room, &mina.peer, now);
    assert_eq!(
        sync.probe_due(&room, &mina.peer, None, now),
        now + PROBE_INTERVAL
    );
    let probed = now + Duration::from_secs(10);
    assert_eq!(
        sync.probe_due(&room, &mina.peer, Some(probed), now),
        probed + PROBE_INTERVAL,
        "the later of the two counts"
    );
}

/// A room of the first profile has no authority holders to ask: an idle one keeps no timer, as
/// before.
#[tokio::test]
async fn a_room_of_the_first_profile_keeps_no_probe_and_no_timer() {
    let rig = trio();
    let (kira, mina, joon) = (&rig.kira, &rig.mina, &rig.joon);
    settle(&[kira, mina, joon]).await;
    kira.clock.advance(Duration::from_secs(600));
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(kira.sync().next_delay(), None);
    assert!(
        kira.sync()
            .state
            .lock()
            .rooms
            .values()
            .all(|held| held.authority.is_empty())
    );
}

// ── a version 3 room: the entries that end a membership or close the room, and a removal by a
// co-operator, reach everybody even when their author is gone at once ─────────────────────────

use super::super::authority_tests::{Room3, archive_body, coop_body, succession_body};
use super::super::fold::{Phase, Role};

/// Kira (creator), Mina and Joon of a version 3 room, each holding it.
struct Trio3 {
    net: Arc<Net>,
    kira: Node,
    mina: Node,
    joon: Node,
    room: RoomId,
}

fn trio3() -> Trio3 {
    let net = Arc::new(Net::default());
    let mut scene = Room3::new();
    let (_, invite_mina, join_mina) = scene.admit(&signer(2), "Mina");
    let (_, invite_joon, join_joon) = scene.admit(&signer(3), "Joon");
    let nodes = [Node::new(&net, 1), Node::new(&net, 2), Node::new(&net, 3)];
    for node in &nodes {
        RoomStore::create(node.data.path(), "session", &scene.genesis).expect("room is created");
        let mut store =
            RoomStore::open_verified(node.data.path(), &scene.room()).expect("room opens");
        for entry in [&invite_mina, &join_mina, &invite_joon, &join_joon] {
            store.ingest(entry.clone()).expect("entry is stored");
        }
    }
    let [kira, mina, joon] = nodes;
    Trio3 {
        net,
        kira,
        mina,
        joon,
        room: scene.room(),
    }
}

fn creator_of(node: &Node, room: &RoomId) -> PeerId {
    node.host
        .read_room(room, |store| store.projected().creator().clone())
        .expect("the room is held")
}

fn phase_of(node: &Node, room: &RoomId) -> Phase {
    node.host
        .read_room(room, |store| store.projected().phase())
        .expect("the room is held")
}

fn holds(node: &Node, room: &RoomId, entry: &VerifiedEntry) -> bool {
    node.host
        .read_room(room, |store| store.set().get(&entry.hash()).is_some())
        .expect("the room is held")
}

/// Kira names Mina her successor and her daemon is stopped at once; Joon was down. The
/// succession reached Mina by Kira's own hand-over, and Joon, started afterwards, learns it from
/// Mina: the former creator is no member to pull from.
#[tokio::test]
async fn a_succession_is_handed_to_every_member_though_its_author_is_gone_at_once() {
    let rig = trio3();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&joon.peer);

    let succession = kira.write(&room, Kind::Succession, succession_body(&mina.peer));
    kira.sync().cycle().await;
    kira.sync().settled().await;
    net.take_down(&kira.peer);

    assert!(holds(mina, &room, &succession), "handed to Mina by Kira");
    assert_eq!(creator_of(mina, &room), mina.peer);
    assert!(
        !is_current(mina, &room, &kira.peer),
        "the former creator left"
    );
    assert!(!holds(joon, &room, &succession), "Joon was down");

    net.bring_up(&joon.peer);
    for _ in 0..3 {
        joon.clock.advance(Duration::from_secs(61));
        mina.clock.advance(Duration::from_secs(61));
        settle(&[joon, mina]).await;
    }
    assert!(holds(joon, &room, &succession));
    assert_eq!(creator_of(joon, &room), mina.peer);
}

/// The archive entry is the creator's last word: a creator that stops at once still leaves
/// every member holding it, and nothing is owed after that.
#[tokio::test]
async fn an_archive_is_handed_to_every_member_though_its_author_is_gone_at_once() {
    let rig = trio3();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&joon.peer);

    let archive = kira.write(&room, Kind::Archive, archive_body());
    kira.sync().cycle().await;
    kira.sync().settled().await;
    net.take_down(&kira.peer);
    assert!(holds(mina, &room, &archive));
    assert!(matches!(phase_of(mina, &room), Phase::Archived { .. }));

    net.bring_up(&joon.peer);
    for _ in 0..3 {
        joon.clock.advance(Duration::from_secs(61));
        mina.clock.advance(Duration::from_secs(61));
        settle(&[joon, mina]).await;
    }
    assert!(holds(joon, &room, &archive));
    assert!(matches!(phase_of(joon, &room), Phase::Archived { .. }));
}

/// A co-operator removes Joon: Joon is no member of Mina's copy any more and is told nothing by
/// the ordinary exchange, so Mina's host hands it the removal; the creator, a member, hears it
/// from Mina. Joon's own copy then shows him removed and reads only.
#[tokio::test]
async fn a_removal_by_a_co_operator_reaches_the_removed_member_and_the_creator() {
    let rig = trio3();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    let appoint = kira.write(&room, Kind::CoopAppoint, coop_body(&mina.peer));
    let kira_role = kira
        .host
        .read_room(&room, |store| store.projected().role_of(&mina.peer))
        .expect("the room is held");
    assert_eq!(
        kira_role,
        Some(Role::CoOperator),
        "premise: the appointment is valid"
    );
    settle(&[kira, mina, joon]).await;
    assert!(holds(mina, &room, &appoint), "the appointment reached Mina");
    let role = mina
        .host
        .read_room(&room, |store| store.projected().role_of(&mina.peer))
        .expect("the room is held");
    assert_eq!(
        role,
        Some(Role::CoOperator),
        "Mina learned she was appointed"
    );

    let removal = mina.write(&room, Kind::Remove, remove_body(&joon.peer));
    for _ in 0..3 {
        for node in [kira, mina, joon] {
            node.clock.advance(Duration::from_secs(61));
        }
        settle(&[mina, kira, joon]).await;
    }

    assert!(
        holds(joon, &room, &removal),
        "the removed member holds the removal"
    );
    assert!(!is_current(joon, &room, &joon.peer));
    assert!(holds(kira, &room, &removal), "the creator holds it too");
    assert!(!is_current(kira, &room, &joon.peer));
    // Mina's duty ends with the removal taken: nothing is owed to the removed member.
    mina.clock.advance(Duration::from_secs(600));
    mina.sync().cycle().await;
    mina.sync().settled().await;
    let state = mina.sync().state.lock();
    let held = state.rooms.get(&room).expect("the room is held");
    assert!(
        held.removed
            .values()
            .all(|duty| !duty.owed && !duty.inflight)
    );
}

fn view_of(node: &Node, room: &RoomId, audience: ViewAudience) -> RoomView {
    let view = node
        .host
        .read_room(room, |store| {
            RoomView::project(store.set(), &store.projection(), audience, &node.peer)
        })
        .expect("the room is held");
    node.host.with_refused(view)
}

#[tokio::test]
async fn a_removal_is_handed_to_the_removed_member_and_nothing_after_it() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (rig.kira, rig.mina, rig.joon, rig.room);
    settle(&[&kira, &mina, &joon]).await;
    net.take_down(&mina.peer);

    let removal = kira.write(&room, Kind::Remove, remove_body(&mina.peer));
    let later = kira.post(&room, "after the removal");
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert!(is_current(&mina, &room, &mina.peer), "Mina was away");

    // The debt is found again in the record after Kira's host restarts.
    let kira = kira.restart(&net);
    kira.sync().start().await;
    kira.sync().settled().await;
    net.bring_up(&mina.peer);
    kira.clock.advance(Duration::from_secs(61));
    kira.sync().cycle().await;
    kira.sync().settled().await;

    assert!(
        !is_current(&mina, &room, &mina.peer),
        "Mina folded herself out"
    );
    let held = |entry: &VerifiedEntry| {
        mina.host
            .read_room(&room, |store| store.set().get(&entry.hash()).is_some())
            .expect("held")
    };
    assert!(held(&removal));
    assert!(
        !held(&later),
        "a removed member receives nothing after its removal"
    );
    // Mina owes nothing more and wants nothing, and Kira's debt is paid.
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert_eq!(mina.sync().next_delay(), None);
    kira.clock.advance(Duration::from_secs(600));
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert_eq!(kira.sync().next_delay(), None);
    assert!(!held(&later));
}

#[tokio::test]
async fn a_post_of_a_removed_member_that_crossed_the_removal_is_refused_and_told_not_stored() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;

    // Kira removes Mina; Mina, who does not know yet, posts and announces it.
    kira.write(&room, Kind::Remove, remove_body(&mina.peer));
    let crossed = mina.post(&room, "from the removed member");
    mina.sync().cycle().await;
    mina.sync().settled().await;

    // The door refused the statement, so the entry was never stored, and the creator's screen
    // says a post was refused: not a member.
    assert!(
        !kira
            .host
            .read_room(&room, |store| store.set().get(&crossed.hash()).is_some())
            .expect("held")
    );
    let creator = view_of(kira, &room, ViewAudience::Writer);
    assert_eq!(creator.voids.len(), 1);
    assert_eq!(creator.voids[0].author, mina.peer);
    assert_eq!(creator.voids[0].why, VoidWhy::NotAMember);
    assert!(
        creator.voids[0].agent_name.is_some(),
        "named by what Mina declared"
    );
    // A member that is not the creator is not told, and nothing says a stranger was refused.
    assert!(view_of(joon, &room, ViewAudience::Writer).voids.is_empty());

    // Kira's host hands Mina the removal; Mina's own copy then names her post as refused.
    kira.sync().cycle().await;
    kira.sync().settled().await;
    assert!(!is_current(mina, &room, &mina.peer));
    let own = view_of(mina, &room, ViewAudience::Writer);
    let refused = own
        .voids
        .iter()
        .find(|void| void.entry == crossed.hash())
        .expect("Mina's post is named as refused");
    assert_eq!(refused.why, VoidWhy::Removed);
    assert!(own.posts.iter().all(|post| post.entry != crossed.hash()));
}

#[tokio::test]
async fn a_removal_is_handed_over_with_what_it_rests_on_from_other_members() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&mina.peer);

    // Joon posts while Mina is away; Kira reads it and removes Mina with it in the entry's past.
    joon.post(&room, "while Mina was away");
    settle(&[joon, kira]).await;
    let removal = kira.write(&room, Kind::Remove, remove_body(&mina.peer));
    kira.sync().cycle().await;
    kira.sync().settled().await;

    net.bring_up(&mina.peer);
    kira.clock.advance(Duration::from_secs(61));
    kira.sync().cycle().await;
    kira.sync().settled().await;

    // The removal is folded, not parked, and Mina holds what it rests on.
    assert!(!is_current(mina, &room, &mina.peer));
    assert!(
        mina.host
            .read_room(&room, |store| store.set().get(&removal.hash()).is_some())
            .expect("held")
    );
    assert_eq!(mina.chats(&room), ["while Mina was away"]);
    assert_eq!(
        mina.host
            .read_room(&room, |store| store.pending_len())
            .expect("held"),
        0
    );
}

#[tokio::test]
async fn a_leave_is_handed_over_with_what_it_rests_on_to_a_member_that_lacks_it() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    settle(&[kira, mina, joon]).await;
    net.take_down(&kira.peer);

    // Joon posts and Mina reads it before she leaves: her leave rests on a post Kira lacks.
    joon.post(&room, "unknown to Kira");
    settle(&[joon, mina]).await;
    let leave = mina.write(&room, Kind::Leave, serde_json::json!({}));
    mina.sync().cycle().await;
    mina.sync().settled().await;

    net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    mina.sync().cycle().await;
    mina.sync().settled().await;

    assert!(!is_current(kira, &room, &mina.peer));
    assert!(
        kira.host
            .read_room(&room, |store| store.set().get(&leave.hash()).is_some())
            .expect("held")
    );
    assert_eq!(kira.chats(&room), ["unknown to Kira"]);
    assert_eq!(
        kira.host
            .read_room(&room, |store| store.pending_len())
            .expect("held"),
        0
    );
}

// ── the live gate: what the exchange says of who this host is up to date with ────────────────

struct Silent;

impl NamedSink for Silent {
    fn named(&self, _room: &RoomId, _naming: &EntryHash, _author: &PeerId) {}
}

#[tokio::test]
async fn a_gate_opens_when_the_exchange_leaves_nothing_owed_and_closes_on_a_failed_send() {
    let rig = trio();
    let (kira, mina, joon, room) = (&rig.kira, &rig.mina, &rig.joon, rig.room);
    assert!(!mina.host.live().is_open(&room, &kira.peer));
    settle(&[kira, mina, joon]).await;
    assert!(mina.host.live().is_open(&room, &kira.peer));
    assert!(mina.host.live().is_open(&room, &joon.peer));

    // A send that fails closes that member's gate, and only that one.
    rig.net.take_down(&kira.peer);
    mina.post(&room, "while Kira is away");
    mina.sync().cycle().await;
    mina.sync().settled().await;
    assert!(!mina.host.live().is_open(&room, &kira.peer));
    assert!(mina.host.live().is_open(&room, &joon.peer));

    // It opens again when the member has spoken and nothing is owed.
    rig.net.bring_up(&kira.peer);
    mina.clock.advance(Duration::from_secs(61));
    settle(&[mina, kira, joon]).await;
    assert!(mina.host.live().is_open(&room, &kira.peer));
}

#[tokio::test]
async fn a_restart_closes_the_gates_and_a_listening_host_opens_them_by_asking() {
    let rig = trio();
    let net = Arc::clone(&rig.net);
    let (kira, mina, joon, room) = (rig.kira, rig.mina, rig.joon, rig.room);
    settle(&[&kira, &mina, &joon]).await;
    assert!(mina.host.live().is_open(&room, &kira.peer));

    // Nobody has anything to say to the restarted host: a host that listens asks for itself.
    let mina = mina.restart(&net);
    assert!(mina.host.bind_named_sink(Arc::new(Silent)));
    assert!(!mina.host.live().is_open(&room, &kira.peer));
    mina.sync().start().await;
    mina.sync().settled().await;
    settle(&[&kira, &mina, &joon]).await;
    assert!(mina.host.live().is_open(&room, &kira.peer));
    assert!(mina.host.live().is_open(&room, &joon.peer));

    // Without a listener nothing is asked for it: the traffic of a host with no agent in the
    // room is what it was.
    let joon = joon.restart(&net);
    let before = net.total("pull");
    joon.sync().start().await;
    joon.sync().settled().await;
    assert_eq!(net.total("pull"), before);
    assert!(!joon.host.live().is_open(&room, &kira.peer));
}

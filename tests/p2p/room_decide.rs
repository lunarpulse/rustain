//! Story 28.4: bundles, conflicts and decisions (profile version 6) between real hosts over
//! real iroh QUIC.
//!
//! Real hosts with a join half, a sync half and an ingress each, and a real store on a disk. The
//! rows of the witness ledger that name `net/`: a conflict shows from the two signed markers
//! alone; a candidate never clears the pair; a member's decision is void on every host and
//! refused by its own; a frame opened before the decider's withdrawal is refused; an accept of a
//! replaced revision is void; a send-back counts and wakes once; a member who posts twice is no
//! disagreement; concurrent decisions resolve to one result in every arrival order; two hosts
//! label the same entries alike. Entries that a test needs to be concurrent are written to a
//! replica on disk while its host is down, which is how two operators who are apart decide.

use std::path::Path;

use rustain::adapters::shared_room::{
    BundleAcceptBody, BundleBody, BundleRef, BundleState, ChatBodyV5, ConflictChoice,
    ConflictState, ContributionBody, DecisionBody, EntryStatus, ItemBody, NamedSink, Outcome,
    Product, RoomAction, RoomRefusal, SendBackBody, TakeBody, Target, ViewAudience, VoidReason,
};

use super::*;

const V6: u16 = 6;
const BIG_WAIT: Duration = Duration::from_secs(240);
const REPO: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

fn descriptor6(name: &str) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: vec![1, 2, 3, 4, 5, V6],
        ..descriptor(name)
    }
}

fn create6(data: &Path, session: &str, creator: &AgentSigner) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor6("creator"),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: V6,
            room: None,
            author: creator.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 10,
            kind: Kind::Genesis,
            body,
        },
    )
    .expect("genesis signs");
    let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
    RoomStore::create(data, session, &genesis).expect("room is created");
    genesis
}

fn admit6(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
) {
    let terms = GenesisBody::from_value(&genesis.entry().body, V6)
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
        V6,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor6(name),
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

/// Kira (creator), Mina and Joon, each paired with the others, each holding what the creator
/// had when the rig was made.
struct World {
    kira: Disk,
    mina: Disk,
    joon: Disk,
    genesis: VerifiedEntry,
    room: RoomId,
}

fn world() -> World {
    let kira = Disk::new(KIRA, &[MINA, JOON]);
    let mina = Disk::new(MINA, &[KIRA, JOON]);
    let joon = Disk::new(JOON, &[KIRA, MINA]);
    let genesis = create6(&kira.data(), "session-kira", &signer(KIRA));
    for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
        admit6(&kira.data(), &genesis, &signer(KIRA), &signer(seed), name);
    }
    World {
        room: genesis.room_id(),
        kira,
        mina,
        joon,
        genesis,
    }
}

impl World {
    /// Mina and Joon hold the room as Kira holds it now.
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

    fn disk(&self, who: u8) -> &Disk {
        match who {
            KIRA => &self.kira,
            MINA => &self.mina,
            _ => &self.joon,
        }
    }

    /// Write one entry of `who` to the replica `who`'s host keeps, while that host is down.
    fn put(&self, who: u8, actor: Actor, kind: Kind, body: serde_json::Value) -> VerifiedEntry {
        open(&self.disk(who).data(), &self.genesis)
            .append_local(
                &signer(who),
                Draft {
                    actor,
                    at_ms: 100,
                    kind,
                    body,
                },
            )
            .expect("the entry is stored")
    }

    /// An entry of `who` that the host's own store would refuse to write because the fold
    /// voids it, signed as a hostile member's host would: on the next place of its feed, citing
    /// the head of every other feed the replica holds. It is stored like any entry that arrives.
    fn forge(&self, who: u8, actor: Actor, kind: Kind, body: serde_json::Value) -> VerifiedEntry {
        let mut store = open(&self.disk(who).data(), &self.genesis);
        let me = peer_of(who);
        let mut heads: std::collections::BTreeMap<(PeerId, Option<Hash32>), (u64, EntryHash)> =
            std::collections::BTreeMap::new();
        for entry in store.set().iter() {
            let head = entry.entry();
            let key = (head.author.clone(), head.membership);
            if heads.get(&key).is_none_or(|(seq, _)| *seq < head.seq) {
                heads.insert(key, (head.seq, entry.hash()));
            }
        }
        let ((_, membership), (seq, prev)) = heads
            .iter()
            .find(|((author, membership), _)| *author == me && membership.is_some())
            .map(|(key, value)| (key.clone(), *value))
            .expect("the author has a feed");
        let mut deps: Vec<EntryHash> = heads
            .iter()
            .filter(|((author, _), _)| *author != me)
            .map(|(_, (_, hash))| *hash)
            .collect();
        deps.sort();
        let signed = sign_entry(
            &signer(who),
            UnsignedEntry {
                v: V6,
                room: Some(self.room),
                author: me,
                membership,
                seq: seq + 1,
                prev: Some(prev),
                deps,
                actor,
                at_ms: 100,
                kind,
                body,
            },
        )
        .expect("the entry signs");
        let entry = verify_entry(signed.as_bytes()).expect("the entry verifies");
        store.ingest(entry.clone()).expect("the entry is stored");
        entry
    }

    fn item(&self, title: &str) -> VerifiedEntry {
        self.put(
            KIRA,
            Actor::Operator,
            Kind::Item,
            ItemBody {
                domain: "docs".to_owned(),
                title: title.to_owned(),
            }
            .to_value()
            .expect("item body"),
        )
    }

    fn take(&self, who: u8, item: &VerifiedEntry) -> VerifiedEntry {
        self.put(
            who,
            Actor::Agent,
            Kind::Take,
            TakeBody { item: item.hash() }.to_value().expect("take"),
        )
    }

    /// `who`'s marker for `item`: a patch that touches `touches` of repository `repo`.
    fn marker(
        &self,
        who: u8,
        item: &VerifiedEntry,
        touches: &[&str],
        resolves: &[&VerifiedEntry],
        supersedes: Option<&VerifiedEntry>,
    ) -> VerifiedEntry {
        self.marker_as(who, item, Product::Patch, touches, resolves, supersedes)
    }

    fn marker_as(
        &self,
        who: u8,
        item: &VerifiedEntry,
        product: Product,
        touches: &[&str],
        resolves: &[&VerifiedEntry],
        supersedes: Option<&VerifiedEntry>,
    ) -> VerifiedEntry {
        let mut resolves: Vec<EntryHash> = resolves.iter().map(|entry| entry.hash()).collect();
        resolves.sort();
        self.put(
            who,
            Actor::Agent,
            Kind::Contribution,
            ContributionBody {
                item: item.hash(),
                content_hash: Hash32::of(
                    format!("{who} {touches:?} {resolves:?} {supersedes:?} {product:?}").as_bytes(),
                ),
                size: 64,
                summary: "a patch".to_owned(),
                product,
                touches: touches.iter().map(|path| (*path).to_owned()).collect(),
                repo: REPO.to_owned(),
                supersedes: supersedes.map(VerifiedEntry::hash),
                resolves,
            }
            .to_value()
            .expect("contribution body"),
        )
    }

    fn bundle(
        &self,
        who: u8,
        lineage: Option<&VerifiedEntry>,
        revision: u32,
        refs: &[(&VerifiedEntry, &VerifiedEntry)],
    ) -> VerifiedEntry {
        let mut refs: Vec<BundleRef> = refs
            .iter()
            .map(|(item, contribution)| BundleRef {
                item: item.hash(),
                contribution: contribution.hash(),
            })
            .collect();
        refs.sort_by_key(|line| line.item);
        self.put(
            who,
            Actor::Agent,
            Kind::Bundle,
            BundleBody {
                lineage: lineage.map(VerifiedEntry::hash),
                revision,
                refs,
            }
            .to_value()
            .expect("bundle body"),
        )
    }

    fn decide(
        &self,
        who: u8,
        a: &VerifiedEntry,
        b: &VerifiedEntry,
        outcome: Outcome,
    ) -> VerifiedEntry {
        let (a, b) = (a.hash().min(b.hash()), a.hash().max(b.hash()));
        self.forge(
            who,
            Actor::Operator,
            Kind::Decision,
            DecisionBody {
                target: Target::Conflict { a, b },
                outcome,
            }
            .to_value()
            .expect("decision body"),
        )
    }

    fn accept(&self, who: u8, bundle: &VerifiedEntry) -> VerifiedEntry {
        self.forge(
            who,
            Actor::Operator,
            Kind::BundleAccept,
            BundleAcceptBody {
                bundle: bundle.hash(),
            }
            .to_value()
            .expect("accept body"),
        )
    }

    fn send_back(
        &self,
        who: u8,
        bundle: &VerifiedEntry,
        items: &[&VerifiedEntry],
    ) -> VerifiedEntry {
        let mut items: Vec<EntryHash> = items.iter().map(|item| item.hash()).collect();
        items.sort();
        self.forge(
            who,
            Actor::Operator,
            Kind::SendBack,
            SendBackBody {
                bundle: bundle.hash(),
                items,
                reason: "the retry is not covered".to_owned(),
            }
            .to_value()
            .expect("send back body"),
        )
    }

    fn appoint(&self, member: u8) -> VerifiedEntry {
        self.put(
            KIRA,
            Actor::Operator,
            Kind::CoopAppoint,
            serde_json::json!({ "member": peer_of(member).as_str() }),
        )
    }

    async fn boot3(&self) -> (Host, Host, Host) {
        let (kira, mina, joon) = (
            boot(&self.kira).await,
            boot(&self.mina).await,
            boot(&self.joon).await,
        );
        introduce(&[&kira, &mina, &joon]).await;
        start_all(&[&kira, &mina, &joon]).await;
        (kira, mina, joon)
    }
}

async fn stop3(hosts: (Host, Host, Host)) {
    hosts.0.stop().await;
    hosts.1.stop().await;
    hosts.2.stop().await;
}

fn status_of(host: &Host, room: &RoomId, entry: &EntryHash) -> Option<EntryStatus> {
    host.host
        .read_room(room, |store| store.projected().status(entry))
        .expect("the room is held")
}

fn conflict_states(host: &Host, room: &RoomId) -> Vec<(EntryHash, EntryHash, ConflictState)> {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .conflicts()
                .iter()
                .map(|found| (found.a, found.b, found.state))
                .collect()
        })
        .expect("the room is held")
}

fn bundle_state(host: &Host, room: &RoomId, bundle: &EntryHash) -> Option<BundleState> {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .bundles()
                .iter()
                .find(|found| found.entry == *bundle)
                .map(|found| found.state.clone())
        })
        .expect("the room is held")
}

fn send_backs(host: &Host, room: &RoomId) -> usize {
    host.host
        .read_room(room, |store| store.projected().send_backs())
        .expect("the room is held")
}

fn is_live(host: &Host, room: &RoomId, entry: &EntryHash) -> bool {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .contributions()
                .iter()
                .find(|found| found.entry == *entry)
                .is_some_and(|found| found.live)
        })
        .expect("the room is held")
}

/// What a host's agent is told, in order.
#[derive(Default)]
struct Told(parking_lot::Mutex<Vec<EntryHash>>);

impl NamedSink for Told {
    fn named(&self, _room: &RoomId, naming: &EntryHash, _author: &PeerId) {
        self.0.lock().push(*naming);
    }
}

fn listen(host: &Host) -> Arc<Told> {
    let told = Arc::new(Told::default());
    assert!(host.host.bind_named_sink(told.clone()));
    told
}

/// Three items; Mina and Joon take one each and post markers that touch `src/lib.rs`; Kira
/// holds the third. Nobody is booted; the replicas of all three carry what each wrote.
struct Pair {
    item_a: VerifiedEntry,
    item_b: VerifiedEntry,
    item_c: VerifiedEntry,
    a: VerifiedEntry,
    b: VerifiedEntry,
    /// Joon's take of its item: what its marker rests on.
    take_b: VerifiedEntry,
}

fn conflict_world() -> (World, Pair) {
    let world = world();
    let item_a = world.item("Retry");
    let item_b = world.item("Backoff");
    let item_c = world.item("Merge");
    world.replicate();
    world.take(MINA, &item_a);
    let take_b = world.take(JOON, &item_b);
    let a = world.marker(MINA, &item_a, &["src/lib.rs"], &[], None);
    let b = world.marker(JOON, &item_b, &["src/lib.rs"], &[], None);
    (
        world,
        Pair {
            item_a,
            item_b,
            item_c,
            a,
            b,
            take_b,
        },
    )
}

fn low_high(a: &VerifiedEntry, b: &VerifiedEntry) -> (EntryHash, EntryHash) {
    (a.hash().min(b.hash()), a.hash().max(b.hash()))
}

async fn converged(world: &World) -> (Host, Host, Host) {
    let hosts = world.boot3().await;
    quiesce(&[&hosts.0, &hosts.1, &hosts.2]).await;
    hosts
}

fn hosts_of(hosts: &(Host, Host, Host)) -> [&Host; 3] {
    [&hosts.0, &hosts.1, &hosts.2]
}

// ── conflicts ────────────────────────────────────────────────────────────────────────────────

/// The producer is offline when the second marker arrives: both markers are marked on the
/// other hosts at once, from the signed markers alone, and the producer sees the same pair
/// when it is back.
#[tokio::test]
async fn conflict_on_second_marker_without_body() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        // Joon's marker reaches Kira's disk while Joon's host is down: it carries no body.
        let mut kira_store = open(&world.kira.data(), &world.genesis);
        for entry in [&pair.take_b, &pair.b] {
            kira_store
                .ingest(entry.clone())
                .expect("Kira holds Joon's take and marker");
        }
        drop(kira_store);
        let (kira, mina) = (boot(&world.kira).await, boot(&world.mina).await);
        introduce(&[&kira, &mina]).await;
        start_all(&[&kira, &mina]).await;
        quiesce(&[&kira, &mina]).await;
        let (low, high) = low_high(&pair.a, &pair.b);
        for (host, session) in [(&kira, "session-kira"), (&mina, "session-mina")] {
            assert_eq!(
                conflict_states(host, &world.room),
                vec![(low, high, ConflictState::Undecided)],
                "the pair shows without a body"
            );
            let view = host
                .host
                .view_for(session, ViewAudience::Writer)
                .expect("view");
            assert_eq!(
                view.contributions
                    .iter()
                    .filter(|found| found.conflicting)
                    .count(),
                2,
                "both markers are marked"
            );
        }
        kira.stop().await;
        mina.stop().await;

        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert_eq!(
                conflict_states(host, &world.room).len(),
                1,
                "Joon sees it too"
            );
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

/// A contribution that names both in `resolves` is a candidate and leaves both live; a
/// contribution that supersedes an original takes it out of the live set, so the pair is
/// withdrawn and never shown as resolved.
#[tokio::test]
async fn candidate_never_clears_pair() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        world.take(KIRA, &pair.item_c);
        // Kira's agent holds the third item and posts the candidate, which touches nothing.
        let candidate = world.marker(KIRA, &pair.item_c, &[], &[&pair.a, &pair.b], None);
        let hosts = converged(&world).await;
        let (low, high) = low_high(&pair.a, &pair.b);
        for host in hosts_of(&hosts) {
            assert_eq!(
                conflict_states(host, &world.room),
                vec![(
                    low,
                    high,
                    ConflictState::Candidate {
                        resolution: candidate.hash()
                    }
                )],
                "a candidate decides nothing"
            );
            assert!(is_live(host, &world.room, &pair.a.hash()));
            assert!(is_live(host, &world.room, &pair.b.hash()));
        }
        stop3(hosts).await;

        // Mina's second marker supersedes her first: the pair of the first is withdrawn.
        let again = world.marker(MINA, &pair.item_a, &["src/lib.rs"], &[], Some(&pair.a));
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert!(!is_live(host, &world.room, &pair.a.hash()));
            let states = conflict_states(host, &world.room);
            let first = states
                .iter()
                .find(|(x, y, _)| (*x, *y) == (low, high))
                .expect("the old pair is still listed");
            assert!(
                matches!(first.2, ConflictState::Withdrawn { .. }),
                "never resolved: {:?}",
                first.2
            );
            let (new_low, new_high) = low_high(&again, &pair.b);
            assert!(
                states
                    .iter()
                    .any(|(x, y, state)| (*x, *y) == (new_low, new_high)
                        && *state == ConflictState::Undecided),
                "the new marker conflicts afresh: {states:?}"
            );
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

/// The candidate is the holder's own fix: it supersedes the original it fixes and names the
/// pair. The pair stays open on every host (it is not withdrawn, and the fix does not conflict
/// with the original it resolves), and Kira's decision about it stands.
#[tokio::test]
async fn candidate_that_replaces_an_original_keeps_the_pair() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        let candidate = world.marker(
            MINA,
            &pair.item_a,
            &["src/lib.rs"],
            &[&pair.a, &pair.b],
            Some(&pair.a),
        );
        let (low, high) = low_high(&pair.a, &pair.b);
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert_eq!(
                conflict_states(host, &world.room),
                vec![(
                    low,
                    high,
                    ConflictState::Candidate {
                        resolution: candidate.hash()
                    }
                )],
                "the pair stays and nothing conflicts with the resolution"
            );
        }
        stop3(hosts).await;
        let keep = world.decide(KIRA, &pair.a, &pair.b, Outcome::KeepBoth);
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert_eq!(
                status_of(host, &world.room, &keep.hash()),
                Some(EntryStatus::Valid)
            );
            assert!(matches!(
                conflict_states(host, &world.room)[0].2,
                ConflictState::Resolved { .. }
            ));
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

// ── who decides ──────────────────────────────────────────────────────────────────────────────

fn keep_both(a: &VerifiedEntry, b: &VerifiedEntry) -> RoomAction {
    let (low, high) = low_high(a, b);
    RoomAction::DecideConflict {
        a: low,
        b: high,
        outcome: ConflictChoice::KeepBoth,
    }
}

/// A decision that arrives while the hosts are live wakes no agent: not the author of either
/// side of the pair, and not any holder.
#[tokio::test]
async fn live_decision_wakes_nobody() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        let hosts = converged(&world).await;
        let (mina_told, joon_told) = (listen(&hosts.1), listen(&hosts.2));
        hosts
            .0
            .host
            .apply(&lease(), "session-kira", keep_both(&pair.a, &pair.b))
            .expect("the creator decides");
        quiesce(&hosts_of(&hosts)).await;
        for host in hosts_of(&hosts) {
            assert!(
                matches!(
                    conflict_states(host, &world.room)[0].2,
                    ConflictState::Resolved { .. }
                ),
                "the decision arrived live on every host"
            );
        }
        assert!(
            mina_told.0.lock().is_empty() && joon_told.0.lock().is_empty(),
            "a decision wakes nobody"
        );
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

/// A member's signed decision is void on every host, and its own host refuses before signing.
#[tokio::test]
async fn member_decision_void() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        let hosts = converged(&world).await;
        let refused = hosts
            .1
            .host
            .apply(&lease(), "session-mina", keep_both(&pair.a, &pair.b));
        assert_eq!(refused.unwrap_err(), RoomRefusal::NotDecider);
        quiesce(&hosts_of(&hosts)).await;
        for host in hosts_of(&hosts) {
            assert_eq!(
                conflict_states(host, &world.room)[0].2,
                ConflictState::Undecided,
                "nothing was written"
            );
        }
        stop3(hosts).await;

        let decision = world.decide(MINA, &pair.a, &pair.b, Outcome::KeepBoth);
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert!(
                matches!(
                    status_of(host, &world.room, &decision.hash()),
                    Some(EntryStatus::Void(found)) if found.reason == VoidReason::NotDecider
                ),
                "void on every host"
            );
            assert_eq!(
                conflict_states(host, &world.room)[0].2,
                ConflictState::Undecided
            );
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

/// A frame opened before the co-operator's role was withdrawn is refused at confirm and
/// writes nothing.
#[tokio::test]
async fn withdrawn_decider_frame_refused() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        world.appoint(JOON);
        let hosts = converged(&world).await;
        let all = hosts_of(&hosts);
        let view = hosts
            .2
            .host
            .view_for("session-joon", ViewAudience::Writer)
            .expect("view");
        assert!(view.may_decide, "Joon may decide while the role stands");

        hosts
            .0
            .host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Withdraw {
                    member: peer_of(JOON),
                },
            )
            .expect("Kira withdraws the role");
        quiesce(&all).await;
        let refused = hosts
            .2
            .host
            .apply(&lease(), "session-joon", keep_both(&pair.a, &pair.b));
        assert_eq!(refused.unwrap_err(), RoomRefusal::NoLongerCoop);
        quiesce(&all).await;
        for host in all {
            assert_eq!(
                conflict_states(host, &world.room)[0].2,
                ConflictState::Undecided
            );
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

// ── bundles ──────────────────────────────────────────────────────────────────────────────────

/// Two items and their markers, met by all three hosts, then every replica holds a bundle at
/// revision 1 by Joon's agent and a second revision that replaces it.
async fn bundled() -> (World, Pair, VerifiedEntry, VerifiedEntry) {
    let (world, pair) = conflict_world();
    let hosts = converged(&world).await;
    stop3(hosts).await;
    let refs = [(&pair.item_a, &pair.a), (&pair.item_b, &pair.b)];
    let first = world.bundle(JOON, None, 1, &refs);
    let second = world.bundle(JOON, Some(&first), 2, &refs);
    for who in [KIRA, MINA] {
        let mut store = open(&world.disk(who).data(), &world.genesis);
        store.ingest(first.clone()).expect("r1 is held");
        store.ingest(second.clone()).expect("r2 is held");
    }
    (world, pair, first, second)
}

/// An accept of r1 written by a creator who holds r2 is void; the accept of r2 stands.
#[tokio::test]
async fn accept_of_replaced_revision_void() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, _pair, first, second) = bundled().await;
        let stale = world.accept(KIRA, &first);
        let fresh = world.accept(KIRA, &second);
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert!(
                matches!(
                    status_of(host, &world.room, &stale.hash()),
                    Some(EntryStatus::Void(found))
                        if found.reason == (VoidReason::Replaced { by: second.hash() })
                ),
                "r1 cannot be accepted once r2 is in the accepter's past"
            );
            assert_eq!(
                status_of(host, &world.room, &fresh.hash()),
                Some(EntryStatus::Valid)
            );
            assert_eq!(
                bundle_state(host, &world.room, &second.hash()),
                Some(BundleState::Accepted { by: fresh.hash() })
            );
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

/// Kira sends back Mina's item: it counts once on every host, wakes Mina's agent once and not
/// Joon's, and a restart that replays the record counts and wakes nobody again.
#[tokio::test]
async fn sendback_counted_once_after_replay() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        let hosts = world.boot3().await;
        let (mina_told, joon_told) = (listen(&hosts.1), listen(&hosts.2));
        quiesce(&hosts_of(&hosts)).await;
        let refs = [(&pair.item_a, &pair.a), (&pair.item_b, &pair.b)];
        let lines: Vec<BundleRef> = refs
            .iter()
            .map(|(item, contribution)| BundleRef {
                item: item.hash(),
                contribution: contribution.hash(),
            })
            .collect();
        let bundle = {
            let host = Arc::clone(&hosts.2.host);
            tokio::task::spawn_blocking(move || {
                host.agent_work(
                    "session-joon",
                    rustain::adapters::shared_room::AgentWork::Bundle { refs: lines },
                )
            })
            .await
            .expect("a worker")
            .expect("Joon's agent posts the bundle")
        };
        quiesce(&hosts_of(&hosts)).await;
        let before = (mina_told.0.lock().len(), joon_told.0.lock().len());
        hosts
            .0
            .host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::SendBack {
                    bundle: bundle.entry,
                    items: vec![pair.item_a.hash()],
                    reason: "the retry is not covered".to_owned(),
                },
            )
            .expect("Kira sends the item back");
        quiesce(&hosts_of(&hosts)).await;
        for host in hosts_of(&hosts) {
            assert_eq!(send_backs(host, &world.room), 1);
        }
        assert_eq!(
            mina_told.0.lock().len(),
            before.0 + 1,
            "the holder is woken once"
        );
        assert_eq!(
            joon_told.0.lock().len(),
            before.1,
            "the other holder is not"
        );
        stop3(hosts).await;

        let hosts = world.boot3().await;
        let replay = listen(&hosts.1);
        quiesce(&hosts_of(&hosts)).await;
        for host in hosts_of(&hosts) {
            assert_eq!(
                send_backs(host, &world.room),
                1,
                "counted once after the replay"
            );
        }
        assert!(
            replay.0.lock().is_empty(),
            "what was read on a return wakes nobody"
        );
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

// ── disagreements ────────────────────────────────────────────────────────────────────────────

/// One member's two positions are no disagreement; a second member's is one, and the positions
/// keep the order they arrived in.
#[tokio::test]
async fn one_member_twice_not_a_disagreement() {
    tokio::time::timeout(BIG_WAIT, async {
        let world = world();
        let item = world.item("Name the option");
        world.replicate();
        world.take(KIRA, &item);
        let mut names = [peer_of(MINA), peer_of(JOON)];
        names.sort();
        world.put(
            KIRA,
            Actor::Operator,
            Kind::Chat,
            ChatBodyV5 {
                text: "mina, joon: what should it be called?".to_owned(),
                names: names.to_vec(),
                reply_to: Some(item.hash()),
                item: Some(item.hash()),
            }
            .to_value()
            .expect("chat body"),
        );
        let hosts = world.boot3().await;
        quiesce(&hosts_of(&hosts)).await;
        stop3(hosts).await;
        // Everyone holds the naming now; Mina posts twice.
        let first = world.marker_as(MINA, &item, Product::Position, &[], &[], None);
        let second = world.marker_as(MINA, &item, Product::Position, &["x"], &[], None);
        let hosts = converged(&world).await;
        let count = |host: &Host| {
            host.host
                .read_room(&world.room, |store| store.projected().disagreements().len())
                .expect("held")
        };
        for host in hosts_of(&hosts) {
            assert_eq!(count(host), 0, "one member twice is no disagreement");
        }
        stop3(hosts).await;

        let third = world.marker_as(JOON, &item, Product::Position, &[], &[], None);
        let hosts = converged(&world).await;
        for host in hosts_of(&hosts) {
            assert_eq!(count(host), 1);
            let positions: Vec<EntryHash> = host
                .host
                .read_room(&world.room, |store| {
                    store.projected().disagreements()[0].positions.clone()
                })
                .expect("held");
            assert_eq!(positions.len(), 3);
            assert!(positions.contains(&first.hash()) && positions.contains(&second.hash()));
            assert!(positions.contains(&third.hash()));
        }
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

// ── concurrent decisions ─────────────────────────────────────────────────────────────────────

/// What every host reads of the decisions about the pair, once they have met in `first`'s order.
async fn met(world: &World, first: u8) -> Vec<String> {
    let hosts = world.boot3().await;
    let (mina_told, joon_told) = (listen(&hosts.1), listen(&hosts.2));
    let all = hosts_of(&hosts);
    let host = match first {
        KIRA => &hosts.0,
        MINA => &hosts.1,
        _ => &hosts.2,
    };
    pass(host, &all).await;
    quiesce(&all).await;
    let read = |host: &Host| -> Vec<String> {
        host.host
            .read_room(&world.room, |store| {
                let projection = store.projected();
                let mut rows: Vec<String> = projection
                    .decisions()
                    .iter()
                    .map(|decision| {
                        format!(
                            "{} by {:?} superseded {:?}",
                            decision.entry.to_hex(),
                            decision.rank,
                            decision.superseded_by.map(|by| by.to_hex())
                        )
                    })
                    .collect();
                rows.extend(
                    projection
                        .conflicts()
                        .iter()
                        .map(|conflict| format!("{:?}", conflict.state)),
                );
                rows.extend(
                    projection
                        .bundles()
                        .iter()
                        .map(|bundle| format!("{:?}", bundle.state)),
                );
                rows.push(format!("send_backs {}", projection.send_backs()));
                rows
            })
            .expect("held")
    };
    let mut rows = read(all[0]);
    for other in &all[1..] {
        assert_eq!(read(other), rows, "every host reads the same result");
    }
    // What the record says of the decisions, in words: the same on every host.
    let said = |host: &Host, session: &str| -> Vec<String> {
        host.host
            .view_for(session, ViewAudience::Writer)
            .expect("view")
            .posts
            .into_iter()
            .filter(|post| post.kind == rustain::adapters::shared_room::PostKind::Decision)
            .map(|post| post.text)
            .collect()
    };
    let words = said(&hosts.0, "session-kira");
    assert_eq!(words, said(&hosts.1, "session-mina"));
    assert_eq!(words, said(&hosts.2, "session-joon"));
    rows.extend(
        words
            .into_iter()
            .map(|text| format!("said: {}", text.replace('\n', " | "))),
    );
    assert!(
        mina_told.0.lock().is_empty() && joon_told.0.lock().is_empty(),
        "a decision of any kind wakes nobody"
    );
    stop3(hosts).await;
    rows
}

/// The creator's decision and a co-operator's, written apart, resolve to the creator's in
/// either order of meeting, and the loser says who it lost to.
#[tokio::test]
async fn concurrent_decisions_creator_wins() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        world.appoint(JOON);
        let hosts = converged(&world).await;
        stop3(hosts).await;
        let by_kira = world.decide(KIRA, &pair.a, &pair.b, Outcome::KeepBoth);
        let by_joon = world.decide(JOON, &pair.a, &pair.b, Outcome::KeepBoth);
        let rows = met(&world, JOON).await;
        assert_eq!(
            rows,
            met(&world, KIRA).await,
            "the arrival order changes nothing"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with(&by_joon.hash().to_hex())
                    && row.contains(&format!("Some(\"{}\")", by_kira.hash().to_hex()))),
            "the co-operator's decision is superseded by the creator's: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("Resolved") && row.contains(&by_kira.hash().to_hex())),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with("said: ")
                && row.ends_with("Superseded by creator (creator).")),
            "the loser says who it lost to: {rows:?}"
        );
    })
    .await
    .expect("finishes in bounded time");
}

/// Two co-operators decide apart: the lower hash stands, whoever arrives first.
#[tokio::test]
async fn coop_vs_coop_lowest_hash() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        world.appoint(MINA);
        world.appoint(JOON);
        let hosts = converged(&world).await;
        stop3(hosts).await;
        let by_mina = world.decide(MINA, &pair.a, &pair.b, Outcome::KeepBoth);
        let by_joon = world.decide(JOON, &pair.a, &pair.b, Outcome::KeepBoth);
        let winner = by_mina.hash().min(by_joon.hash());
        let rows = met(&world, MINA).await;
        assert_eq!(rows, met(&world, JOON).await);
        assert!(
            rows.iter()
                .any(|row| row.contains("Resolved") && row.contains(&winner.to_hex())),
            "the lowest hash stands: {rows:?}"
        );
    })
    .await
    .expect("finishes in bounded time");
}

/// The creator's accept and a co-operator's send-back of the same revision, written apart: the
/// accept stands, the send-back counts for nothing, in either order.
#[tokio::test]
async fn accept_vs_sendback_opposite_orders() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        world.appoint(JOON);
        let hosts = converged(&world).await;
        stop3(hosts).await;
        let refs = [(&pair.item_a, &pair.a), (&pair.item_b, &pair.b)];
        let bundle = world.bundle(MINA, None, 1, &refs);
        for who in [KIRA, JOON] {
            open(&world.disk(who).data(), &world.genesis)
                .ingest(bundle.clone())
                .expect("the bundle is held");
        }
        let accept = world.accept(KIRA, &bundle);
        let sent = world.send_back(JOON, &bundle, &[&pair.item_a]);
        let rows = met(&world, JOON).await;
        assert_eq!(rows, met(&world, KIRA).await);
        assert!(
            rows.iter()
                .any(|row| row.contains("Accepted") && row.contains(&accept.hash().to_hex())),
            "{rows:?}"
        );
        assert!(rows.contains(&"send_backs 0".to_owned()), "{rows:?}");
        let _ = sent;
    })
    .await
    .expect("finishes in bounded time");
}

// ── labels ───────────────────────────────────────────────────────────────────────────────────

/// Two hosts that hold the same entries name them with the same labels.
#[tokio::test]
async fn decision_labels_two_hosts() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, pair) = conflict_world();
        let hosts = converged(&world).await;
        hosts
            .0
            .host
            .apply(&lease(), "session-kira", keep_both(&pair.a, &pair.b))
            .expect("Kira keeps both");
        quiesce(&hosts_of(&hosts)).await;
        let labels = |host: &Host, session: &str| {
            let view = host
                .host
                .view_for(session, ViewAudience::Writer)
                .expect("view");
            let conflict = view.conflicts[0].clone();
            (
                view.items
                    .iter()
                    .map(|item| item.label.clone())
                    .collect::<Vec<_>>(),
                view.contributions
                    .iter()
                    .map(|each| each.label.clone())
                    .collect::<Vec<_>>(),
                (conflict.a_label, conflict.b_label),
            )
        };
        assert_eq!(
            labels(&hosts.0, "session-kira"),
            labels(&hosts.1, "session-mina")
        );
        assert_eq!(
            labels(&hosts.0, "session-kira"),
            labels(&hosts.2, "session-joon")
        );
        stop3(hosts).await;
    })
    .await
    .expect("finishes in bounded time");
}

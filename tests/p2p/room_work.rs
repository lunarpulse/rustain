//! Story 28.3: the work of the room (profile version 5) between real hosts over real iroh QUIC.
//!
//! Real hosts, a join half, a sync half and an ingress each, with a real store on a disk and a
//! real artifact store for each producer. The rows of the witness ledger that name `net/`:
//! concurrent takes fold to one holder in either delivery order; a position needs a naming and
//! only the holder's contribution closes the discussion; a body of 16,777,216 bytes is posted
//! and carried between two hosts, hash checked, and one byte more is told to its producer and
//! posted nowhere; a removed member, a stranger's hash and another room's are refused; the log
//! of who fetched stays on the producer's disk.

use std::path::Path;

use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::shared_room::{
    AgentSay, AgentWork, DiscussionState, EntryStatus, ItemBody, ItemState, Product, RoomAction,
    RoomRefusal, TakeBody, ViewAudience, Void, VoidReason, WorkReceipt,
};
use rustain::domain::models::{
    AgentId, ArtifactId, ArtifactKind, CapabilityTokenId, EvidenceArtifactDraft, HostBinding,
};
use rustain::domain::ports::ArtifactStore;

use super::*;

const V5: u16 = 5;
const BIG_WAIT: Duration = Duration::from_secs(240);

fn descriptor5(name: &str) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: vec![1, 2, 3, 4, V5],
        ..descriptor(name)
    }
}

/// A room of version 5 of `creator`, created in `data` and bound to `session`.
fn create5(data: &Path, session: &str, creator: &AgentSigner) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor5("creator"),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: V5,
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

/// The creator invites `member` by the relay the others reach it by; it accepts; the creator
/// appends the join.
fn admit5(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
) {
    let terms = GenesisBody::from_value(&genesis.entry().body, V5)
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
        V5,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor5(name),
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

/// A room of Kira (creator), Mina and Joon, each paired with the others and holding a replica
/// of what the creator had admitted; each with a workspace of its own.
struct Rig {
    kira: Disk,
    mina: Disk,
    joon: Disk,
    genesis: VerifiedEntry,
    room: RoomId,
    spaces: [tempfile::TempDir; 3],
}

fn rig() -> Rig {
    let kira = Disk::new(KIRA, &[MINA, JOON]);
    let mina = Disk::new(MINA, &[KIRA, JOON]);
    let joon = Disk::new(JOON, &[KIRA, MINA]);
    let genesis = create5(&kira.data(), "session-kira", &signer(KIRA));
    for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
        admit5(&kira.data(), &genesis, &signer(KIRA), &signer(seed), name);
    }
    Rig {
        room: genesis.room_id(),
        kira,
        mina,
        joon,
        genesis,
        spaces: std::array::from_fn(|_| tempfile::tempdir().expect("workspace")),
    }
}

impl Rig {
    /// Everyone holds the room as Kira holds it now.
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

    /// Boot the three hosts, each with the artifact store of its own workspace.
    async fn boot_all(&self) -> (Host, Host, Host) {
        let (kira, mina, joon) = (
            boot(&self.kira).await,
            boot(&self.mina).await,
            boot(&self.joon).await,
        );
        for (host, space) in [&kira, &mina, &joon].into_iter().zip(&self.spaces) {
            assert!(host.host.bind_workspace(space.path().to_path_buf()));
            assert!(
                host.host
                    .bind_artifacts(Arc::new(FileSystemArtifactStore::new(space.path())))
            );
        }
        introduce(&[&kira, &mina, &joon]).await;
        start_all(&[&kira, &mina, &joon]).await;
        (kira, mina, joon)
    }
}

fn post_item(data: &Path, genesis: &VerifiedEntry, domain: &str, title: &str) -> VerifiedEntry {
    open(data, genesis)
        .append_local(
            &signer(KIRA),
            Draft {
                actor: Actor::Operator,
                at_ms: 30,
                kind: Kind::Item,
                body: ItemBody {
                    domain: domain.to_owned(),
                    title: title.to_owned(),
                }
                .to_value()
                .expect("item body"),
            },
        )
        .expect("the item is stored")
}

/// `who`'s agent takes `item` on the replica at `data`, behind its host's back.
fn take_by(data: &Path, genesis: &VerifiedEntry, who: u8, item: &VerifiedEntry) -> VerifiedEntry {
    open(data, genesis)
        .append_local(
            &signer(who),
            Draft {
                actor: Actor::Agent,
                at_ms: 40,
                kind: Kind::Take,
                body: TakeBody { item: item.hash() }
                    .to_value()
                    .expect("take body"),
            },
        )
        .expect("the take is stored")
}

fn state_of(host: &Host, room: &RoomId, item: &EntryHash) -> Option<ItemState> {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .item(item)
                .map(|found| found.state.clone())
        })
        .expect("the room is held")
}

fn discussion_of(host: &Host, room: &RoomId, item: &EntryHash) -> Option<DiscussionState> {
    host.host
        .read_room(room, |store| {
            store.projected().item(item).map(|found| found.discussion)
        })
        .expect("the room is held")
}

fn status_of(host: &Host, room: &RoomId, entry: &EntryHash) -> Option<EntryStatus> {
    host.host
        .read_room(room, |store| store.projected().status(entry))
        .expect("the room is held")
}

fn contributions_on(host: &Host, room: &RoomId) -> usize {
    host.host
        .read_room(room, |store| store.projected().contributions().len())
        .expect("the room is held")
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("a worker")
}

async fn agent_work(
    host: &Host,
    session: &'static str,
    work: AgentWork,
) -> Result<WorkReceipt, RoomRefusal> {
    let host = Arc::clone(&host.host);
    blocking(move || host.agent_work(session, work)).await
}

/// A report of `body` in the artifact store of `space`.
async fn stored(space: &Path, body: &[u8]) -> ArtifactId {
    FileSystemArtifactStore::new(space)
        .put(
            EvidenceArtifactDraft {
                kind: ArtifactKind::Evidence,
                producer: AgentId::new(),
                authority: CapabilityTokenId::nil(),
                provenance: Vec::new(),
                depends_on: Vec::new(),
                review: None,
                host: HostBinding::new("host", "workspace"),
            },
            body,
        )
        .await
        .expect("the artifact is stored")
        .id
}

fn contribute(item: &EntryHash, artifact: ArtifactId, product: Product) -> AgentWork {
    AgentWork::Contribute {
        item: *item,
        artifact,
        summary: "a product".to_owned(),
        product,
        resolves: None,
    }
}

/// Pseudo-random bytes that are no text and never repeat a chunk.
fn bytes(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

// ── concurrent takes ─────────────────────────────────────────────────────────────────────────

/// Mina's and Joon's agents take the item while apart; the hosts then meet, `first` being the
/// one that meets Kira first. Returns who holds it on every host, after checking they agree,
/// and the winning entry.
async fn takes_meeting(first: u8) -> (PeerId, EntryHash) {
    let rig = rig();
    let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
    rig.replicate();
    let by_mina = take_by(&rig.mina.data(), &rig.genesis, MINA, &item);
    let by_joon = take_by(&rig.joon.data(), &rig.genesis, JOON, &item);
    let (winner, holder) = if by_mina.hash() < by_joon.hash() {
        (by_mina.hash(), peer_of(MINA))
    } else {
        (by_joon.hash(), peer_of(JOON))
    };

    let (kira, mina, joon) = rig.boot_all().await;
    let hosts = [&kira, &mina, &joon];
    let first_host = if first == MINA { &mina } else { &joon };
    pass(first_host, &hosts).await;
    quiesce(&hosts).await;

    for host in hosts {
        assert_eq!(
            state_of(host, &rig.room, &item.hash()),
            Some(ItemState::Taken {
                holder: holder.clone(),
                take: winner
            }),
            "every host reads one holder"
        );
    }
    let loser = if winner == by_mina.hash() {
        by_joon.hash()
    } else {
        by_mina.hash()
    };
    for host in hosts {
        assert!(
            matches!(
                status_of(host, &rig.room, &loser),
                Some(EntryStatus::Void(Void {
                    reason: VoidReason::TakeLost { .. },
                    ..
                }))
            ),
            "the other take lost on every host"
        );
    }
    for host in [kira, mina, joon] {
        host.stop().await;
    }
    (holder, winner)
}

#[tokio::test]
async fn concurrent_takes_either_order() {
    tokio::time::timeout(BIG_WAIT, async {
        // The takes are signed with fixed clocks and seeds: the same two entries each time, so
        // the same winner whichever host meets the creator first.
        let (a, winner_a) = takes_meeting(MINA).await;
        let (b, winner_b) = takes_meeting(JOON).await;
        assert_eq!((a, winner_a), (b, winner_b));
    })
    .await
    .expect("finishes in bounded time");
}

// ── positions and the holder's contribution ──────────────────────────────────────────────────

#[tokio::test]
async fn contribution_closes_only_holder() {
    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;

        agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
            .await
            .expect("Mina's agent takes the item");
        quiesce(&hosts).await;

        // Joon was never named in the item's discussion: its position is refused by its own
        // host, nothing is written, and the same for a patch even once he is named.
        let report = stored(rig.spaces[2].path(), b"a position, in words").await;
        assert_eq!(
            agent_work(
                &joon,
                "session-joon",
                contribute(&item.hash(), report.clone(), Product::Position)
            )
            .await
            .unwrap_err(),
            RoomRefusal::NotNamedHere
        );
        assert_eq!(contributions_on(&joon, &rig.room), 0);

        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Post {
                    text: "joon, what do you think?".to_owned(),
                    names: vec![peer_of(JOON)],
                    reply_to: Some(item.hash()),
                },
            )
            .expect("Kira's operator names Joon in the item's discussion");
        quiesce(&hosts).await;
        assert_eq!(
            agent_work(
                &joon,
                "session-joon",
                contribute(&item.hash(), report.clone(), Product::Patch)
            )
            .await
            .unwrap_err(),
            RoomRefusal::NotHolder
        );
        agent_work(
            &joon,
            "session-joon",
            contribute(&item.hash(), report, Product::Position),
        )
        .await
        .expect("a named non-holder gives a position");
        quiesce(&hosts).await;
        for host in hosts {
            assert_eq!(contributions_on(host, &rig.room), 1);
            assert!(matches!(
                state_of(host, &rig.room, &item.hash()),
                Some(ItemState::Taken { .. })
            ));
            assert_eq!(
                discussion_of(host, &rig.room, &item.hash()),
                Some(DiscussionState::Open),
                "a position closes nothing"
            );
        }

        // The holder's contribution closes it, on every host.
        let patch = stored(rig.spaces[1].path(), b"the holder's report").await;
        let given = agent_work(
            &mina,
            "session-mina",
            contribute(&item.hash(), patch, Product::Report),
        )
        .await
        .expect("the holder contributes");
        quiesce(&hosts).await;
        for host in hosts {
            assert!(matches!(
                state_of(host, &rig.room, &item.hash()),
                Some(ItemState::Contributed { .. })
            ));
            assert!(matches!(
                discussion_of(host, &rig.room, &item.hash()),
                Some(DiscussionState::Closed { by, .. }) if by == given.entry
            ));
        }
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── the body, over the wire ──────────────────────────────────────────────────────────────────

/// Mina contributes `body` to an item she holds; Joon fetches it. Returns what Joon's host
/// holds under the hash afterwards, and the rig's three hosts for the caller to stop.
async fn carried(body: Vec<u8>) -> (Rig, Host, Host, Host, EntryHash, Vec<u8>) {
    let rig = rig();
    let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Carry the body");
    rig.replicate();
    let (kira, mina, joon) = rig.boot_all().await;
    let hosts = [&kira, &mina, &joon];
    quiesce(&hosts).await;
    agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
        .await
        .expect("Mina's agent takes the item");
    let artifact = stored(rig.spaces[1].path(), &body).await;
    let given = agent_work(
        &mina,
        "session-mina",
        contribute(&item.hash(), artifact, Product::Report),
    )
    .await
    .expect("the contribution is posted");
    quiesce(&hosts).await;

    let (host, room, entry) = (Arc::clone(&joon.host), rig.room, given.entry);
    blocking(move || host.fetch_body(&room, &entry))
        .await
        .expect("Joon's host fetches the body");
    let held: Vec<u8> = std::fs::read(
        rig.joon
            .data()
            .join("shared-rooms")
            .join(rig.room.to_hex())
            .join("bodies")
            .join(Hash32::of(&body).to_hex()),
    )
    .expect("the body is on Joon's disk");
    (rig, kira, mina, joon, given.entry, held)
}

#[tokio::test]
async fn body_fetch_chunks_hash() {
    tokio::time::timeout(BIG_WAIT, async {
        let body = bytes(2 * 1024 * 1024 + 4_321);
        let (rig, kira, mina, joon, _, held) = carried(body.clone()).await;
        assert_eq!(held, body, "three chunks arrive whole and equal");
        // The fetch left a line on the producer's disk and none anywhere else.
        let served = |disk: &Disk| {
            let log = disk
                .data()
                .join("shared-rooms")
                .join(rig.room.to_hex())
                .join("served.jsonl");
            std::fs::read_to_string(log).unwrap_or_default()
        };
        assert!(
            served(&rig.mina).contains(peer_of(JOON).as_str()),
            "the producer logs who fetched"
        );
        assert!(served(&rig.joon).is_empty(), "the log is local");
        assert!(served(&rig.kira).is_empty(), "the log is local");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn product_16mib_inclusive_and_over() {
    tokio::time::timeout(BIG_WAIT, async {
        // 16,777,216 bytes are accepted, posted and carried.
        let body = bytes(16 * 1024 * 1024);
        let (rig, kira, mina, joon, _, held) = carried(body.clone()).await;
        assert_eq!(held.len(), body.len());
        assert_eq!(Hash32::of(&held), Hash32::of(&body), "the hash holds");

        // One byte more posts nothing and is told to the producer alone.
        let item = rig
            .kira
            .data()
            .exists()
            .then(|| {
                mina.host
                    .read_room(&rig.room, |store| store.projected().items()[0].entry)
                    .expect("the item")
            })
            .expect("the room");
        let before = contributions_on(&mina, &rig.room);
        let over = stored(rig.spaces[1].path(), &bytes(16 * 1024 * 1024 + 1)).await;
        assert_eq!(
            agent_work(
                &mina,
                "session-mina",
                contribute(&item, over, Product::Report)
            )
            .await
            .unwrap_err(),
            RoomRefusal::ProductTooLarge
        );
        quiesce(&[&kira, &mina, &joon]).await;
        for host in [&kira, &mina, &joon] {
            assert_eq!(contributions_on(host, &rig.room), before, "nothing posted");
        }
        let told = |host: &Host, session: &'static str| {
            host.host
                .view_for(session, ViewAudience::Writer)
                .expect("a view")
                .notice
        };
        assert_eq!(
            told(&mina, "session-mina").as_deref(),
            Some("Not posted: the body is 17 MB and the room takes up to 16 MB.")
        );
        assert_eq!(told(&kira, "session-kira"), None, "no other member is told");
        assert_eq!(told(&joon, "session-joon"), None, "no other member is told");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── refusals ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn body_refusals() {
    tokio::time::timeout(BIG_WAIT, async {
        let body = bytes(300 * 1024);
        let (rig, kira, mina, joon, _, _) = carried(body.clone()).await;
        let hash = Hash32::of(&body);
        let serve = |host: &Host, who: u8, hash: Hash32, room: RoomId| {
            host.host
                .serve_body(&room, &peer_of(who), &hash)
                .map(|_| ())
        };

        // A current member is served; a stranger, an unposted hash and another room are not.
        assert!(serve(&mina, JOON, hash, rig.room).is_ok());
        assert_eq!(
            serve(&mina, OTHER_SEED, hash, rig.room).unwrap_err(),
            LinkRefusal::NotMember
        );
        assert_eq!(
            serve(&mina, JOON, Hash32::of(b"never posted"), rig.room).unwrap_err(),
            LinkRefusal::UnknownBody
        );
        assert!(
            serve(
                &mina,
                JOON,
                hash,
                RoomId::from_hash(Hash32::of(b"elsewhere"))
            )
            .is_err()
        );
        // Nobody serves what its agent did not post: Kira holds no such body, and Joon holds
        // it (he fetched it) but never posted it.
        assert_eq!(
            serve(&kira, JOON, hash, rig.room).unwrap_err(),
            LinkRefusal::UnknownBody
        );
        assert_eq!(
            serve(&joon, KIRA, hash, rig.room).unwrap_err(),
            LinkRefusal::UnknownBody
        );

        // A removed member is refused, on the producer's own fresh projection.
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Remove {
                    target: peer_of(JOON),
                },
            )
            .expect("the creator removes Joon");
        quiesce(&[&kira, &mina]).await;
        assert_eq!(
            serve(&mina, JOON, hash, rig.room).unwrap_err(),
            LinkRefusal::NotMember
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

/// Not a member of any room of these tests.
const OTHER_SEED: u8 = 99;

// ── an item's own mediator ───────────────────────────────────────────────────────────────────

fn proposal(item: &EntryHash) -> AgentSay {
    AgentSay::Proposal {
        discussion: *item,
        note: Some("nothing is left".to_owned()),
    }
}

#[tokio::test]
async fn item_mediator_scope() {
    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let first = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        let second = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the lexer");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;

        // The room's mediator is the creator's agent: it proposes closing the discussion of
        // either item, and no other member's agent does.
        assert_eq!(
            mina.host
                .agent_say("session-mina", proposal(&first.hash()))
                .unwrap_err(),
            RoomRefusal::NotMediator
        );

        // The creator names Mina mediator of the first item alone.
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Mediator {
                    member: peer_of(MINA),
                    item: Some(first.hash()),
                },
            )
            .expect("the creator names a mediator for one item");
        quiesce(&hosts).await;
        for host in hosts {
            let (one, two, room) = host
                .host
                .read_room(&rig.room, |store| {
                    let projection = store.projected();
                    (
                        projection.item_mediator(&first.hash()).clone(),
                        projection.item_mediator(&second.hash()).clone(),
                        projection.mediator().clone(),
                    )
                })
                .expect("the room is held");
            assert_eq!(one, peer_of(MINA), "the scope is the item");
            assert_eq!(
                two,
                peer_of(KIRA),
                "the other item keeps the room's mediator"
            );
            assert_eq!(room, peer_of(KIRA), "the room's does not move");
        }
        mina.host
            .agent_say("session-mina", proposal(&first.hash()))
            .expect("the item's mediator proposes closing its discussion");
        assert_eq!(
            mina.host
                .agent_say("session-mina", proposal(&second.hash()))
                .unwrap_err(),
            RoomRefusal::NotMediator,
            "the same attempt on the other item is refused"
        );
        assert_eq!(
            kira.host
                .agent_say("session-kira", proposal(&first.hash()))
                .unwrap_err(),
            RoomRefusal::NotMediator,
            "the room's mediator does not speak for an item that has one of its own"
        );
        kira.host
            .agent_say("session-kira", proposal(&second.hash()))
            .expect("the room's mediator still mediates the other item");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── what a patch touches ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn touches_come_from_the_patch_not_the_words() {
    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;
        agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
            .await
            .expect("Mina's agent takes the item");
        let patch = stored(
            rig.spaces[1].path(),
            b"--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .await;
        agent_work(
            &mina,
            "session-mina",
            AgentWork::Contribute {
                item: item.hash(),
                artifact: patch,
                summary: "touches docs/guide.md only".to_owned(),
                product: Product::Patch,
                resolves: None,
            },
        )
        .await
        .expect("the patch is posted");
        quiesce(&hosts).await;
        for host in hosts {
            let touches = host
                .host
                .read_room(&rig.room, |store| {
                    store.projected().contributions()[0].touches.clone()
                })
                .expect("the room is held");
            assert_eq!(touches, vec!["src/lib.rs".to_owned()]);
        }
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── review fixes ─────────────────────────────────────────────────────────────────────────────

/// A position of a named non-holder on a discussion the opener closed is refused by the agent's
/// own host before anything is kept or signed: every host would void it, and the agent must not
/// be told that it contributed.
#[tokio::test]
async fn a_position_on_a_closed_discussion_is_refused_before_it_is_signed() {
    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;
        agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
            .await
            .expect("Mina's agent takes the item");
        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::Post {
                    text: "joon, what do you think?".to_owned(),
                    names: vec![peer_of(JOON)],
                    reply_to: Some(item.hash()),
                },
            )
            .expect("Joon is named in the item's discussion");
        quiesce(&hosts).await;
        let report = stored(rig.spaces[2].path(), b"a late position").await;
        // Control: while the discussion is open the same position is accepted by the host.
        assert!(
            agent_work(
                &joon,
                "session-joon",
                contribute(&item.hash(), report.clone(), Product::Position)
            )
            .await
            .is_ok()
        );
        quiesce(&hosts).await;

        kira.host
            .apply(
                &lease(),
                "session-kira",
                RoomAction::CloseDiscussion {
                    item: item.hash(),
                    proposal: None,
                    kept: false,
                },
            )
            .expect("the opener closes the discussion");
        quiesce(&hosts).await;
        let before = contributions_on(&joon, &rig.room);
        assert_eq!(
            agent_work(
                &joon,
                "session-joon",
                contribute(&item.hash(), report, Product::Position)
            )
            .await
            .unwrap_err(),
            RoomRefusal::DiscussionClosed
        );
        assert_eq!(contributions_on(&joon, &rig.room), before, "nothing signed");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

/// The refusal of a take of a held item says who holds it, as the room's record has it.
#[tokio::test]
async fn a_take_of_a_held_item_names_its_holder_in_the_agents_answer() {
    use rustain::adapters::shared_room::{WorkTool, item_labels};
    use rustain::domain::models::turn::TurnRoute;

    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;
        agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
            .await
            .expect("Mina's agent takes the item");
        quiesce(&hosts).await;

        let label = joon
            .host
            .read_room(&rig.room, |store| {
                let all = store
                    .projected()
                    .items()
                    .iter()
                    .map(|item| item.entry)
                    .collect();
                item_labels(&all)[&item.hash()].clone()
            })
            .expect("the room is held");
        let tool = WorkTool::new();
        assert!(tool.bind_host(Arc::clone(&joon.host)));
        let answer = tool
            .execute(
                "t1",
                serde_json::json!({"action": "take", "item": label}),
                Some(TurnRoute::Interactive),
                "session-joon",
            )
            .await
            .expect("the tool answers");
        assert!(answer.is_error, "{}", answer.content);
        assert!(
            answer.content.contains(&format!(
                "{label} is already held by \"Mina-agent\" of \"Mina\" (declared names)"
            )),
            "{}",
            answer.content
        );
        assert!(answer.content.contains("Nothing was sent"));
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

/// `u` on a contribution shares its verified body: a host that holds it takes the share, one
/// that does not (or whose body is above what a model reads whole) refuses it.
#[tokio::test]
async fn a_verified_body_of_at_most_32_kib_can_be_shared_and_nothing_else_can() {
    tokio::time::timeout(BIG_WAIT, async {
        let (rig, kira, mina, joon, entry, _) = carried(b"a short report, in words".to_vec()).await;
        let share = |host: &Host, who: &'static str| {
            host.host.apply(
                &lease(),
                who,
                RoomAction::Share {
                    entries: vec![entry],
                },
            )
        };
        assert_eq!(
            share(&kira, "session-kira").unwrap_err(),
            RoomRefusal::BodyNotHeld,
            "Kira never fetched it"
        );
        share(&joon, "session-joon").expect("Joon holds the verified body");
        assert_eq!(joon.host.shared_for(&rig.room), vec![entry]);
        for host in [kira, mina, joon] {
            host.stop().await;
        }

        let (rig, kira, mina, joon, entry, _) = carried(vec![b'x'; 40 * 1024]).await;
        assert_eq!(
            joon.host
                .apply(
                    &lease(),
                    "session-joon",
                    RoomAction::Share {
                        entries: vec![entry]
                    }
                )
                .unwrap_err(),
            RoomRefusal::UnknownEntry,
            "above 32 KiB no model reads it whole"
        );
        assert!(joon.host.shared_for(&rig.room).is_empty());
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

/// The holder's model reads the item's own discussion, newest first: the messages that answer the
/// item directly, not only the chain the naming replies to. The naming itself is not repeated.
#[tokio::test]
async fn the_held_item_context_lists_the_items_discussion_newest_first() {
    use rustain::adapters::conversation::room_input::{HeldContext, RoomItems};

    tokio::time::timeout(BIG_WAIT, async {
        let rig = rig();
        let item = post_item(&rig.kira.data(), &rig.genesis, "docs", "Fix the parser");
        rig.replicate();
        let (kira, mina, joon) = rig.boot_all().await;
        let hosts = [&kira, &mina, &joon];
        quiesce(&hosts).await;
        agent_work(&mina, "session-mina", AgentWork::Take { item: item.hash() })
            .await
            .expect("Mina's agent takes the item");
        for (text, names) in [
            ("first answer", vec![]),
            ("second answer", vec![]),
            ("mina, over to you", vec![peer_of(MINA)]),
        ] {
            kira.host
                .apply(
                    &lease(),
                    "session-kira",
                    RoomAction::Post {
                        text: text.to_owned(),
                        names,
                        reply_to: Some(item.hash()),
                    },
                )
                .expect("Kira answers the item");
        }
        quiesce(&hosts).await;

        let (discussion, title) = mina
            .host
            .read_room(&rig.room, |store| {
                let projection = store.projected();
                let naming = projection
                    .posts()
                    .iter()
                    .find(|post| post.text == "mina, over to you")
                    .expect("the naming is held")
                    .entry;
                let alias = |_: &PeerId| None;
                let fetched = |_: &Hash32| true;
                let held = RoomItems::new(projection, &alias, &fetched)
                    .held(&rig.room, &peer_of(MINA), &naming)
                    .expect("Mina holds the item");
                (
                    held.discussion
                        .iter()
                        .map(|earlier| earlier.text.clone())
                        .collect::<Vec<_>>(),
                    held.title,
                )
            })
            .expect("the room is held");
        assert_eq!(title, "Fix the parser");
        assert_eq!(
            discussion,
            vec!["second answer".to_owned(), "first answer".to_owned()],
            "newest first, and without the message that named her"
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

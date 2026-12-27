//! Story 28.5: the approvals that stay home (profile version 7) between real hosts over real
//! iroh QUIC.
//!
//! Real hosts with a join half, a sync half, an ingress and an approval link each, and a real
//! store on a disk. The rows of the witness ledger that name `net/`: the signed record of the
//! fallback (permission, wait, clear) reaches every host and folds alike; the creator's request
//! reaches the waiting host only as a frame of the current creator, and the waiting host judges it
//! with its **own** clock and its own permission, never the asker's; a frame of any other member
//! is refused before anything private is released; a deny needs no detail; version 6 rooms keep
//! the old rules. Time is injected: each host reads its own mock clock, advanced explicitly.
//!
//! The waiting host's brain here is a recorder that asks the host's own `approval_standing`
//! (the same judgment the daemon's backend makes first). What the daemon's approval runtime does
//! with an allow (the call runs once, nothing else) is proved against the real runtime in
//! `daemon::server::room_approvals_tests`, not here.

use std::path::Path;

use async_trait::async_trait;
use rustain::adapters::share::PrivateText;
use rustain::adapters::shared_room::wire::{ApprovalDetail, RoomOp, RoomRequest};
use rustain::adapters::shared_room::{
    ApprovalWaitBody, Detail, FallbackBackend, FallbackOutcome, FallbackRefusal, ItemBody,
    PrivateOffer, Profile, RoomAction, RoomAnswer, TakeBody, WaitClass,
};
use rustain::domain::clock::Clock as _;

use super::*;

const V7: u16 = 7;

fn descriptor7(name: &str) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: vec![1, 2, 3, 4, 5, 6, V7],
        domain: "dev".to_owned(),
        ..descriptor(name)
    }
}

fn create7(data: &Path, session: &str, creator: &AgentSigner, version: u16) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor7("creator"),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: version,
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

fn admit7(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
    version: u16,
) {
    let terms = GenesisBody::from_value(&genesis.entry().body, version)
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
        version,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor7(name),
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

/// Kira (creator), Mina (holds an item and waits) and Joon (a member).
struct World {
    kira: Disk,
    mina: Disk,
    joon: Disk,
    room: RoomId,
    wait: EntryHash,
}

/// A room of `version` in which Mina's agent holds an item and has a published wait.
fn world(version: u16) -> World {
    let kira = Disk::new(KIRA, &[MINA, JOON]);
    let mina = Disk::new(MINA, &[KIRA, JOON]);
    let joon = Disk::new(JOON, &[KIRA, MINA]);
    let genesis = create7(&kira.data(), "session-kira", &signer(KIRA), version);
    for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
        admit7(
            &kira.data(),
            &genesis,
            &signer(KIRA),
            &signer(seed),
            name,
            version,
        );
    }
    let item = open(&kira.data(), &genesis)
        .append_local(
            &signer(KIRA),
            Draft {
                actor: Actor::Operator,
                at_ms: 7,
                kind: Kind::Item,
                body: ItemBody {
                    domain: "dev".to_owned(),
                    title: "Parser".to_owned(),
                }
                .to_value()
                .expect("item body"),
            },
        )
        .expect("item is stored");
    replicate(&kira.data(), &mina.data(), "session-mina", &genesis);
    replicate(&kira.data(), &joon.data(), "session-joon", &genesis);
    let mut store = open(&mina.data(), &genesis);
    store
        .append_local(
            &signer(MINA),
            Draft {
                actor: Actor::Agent,
                at_ms: 8,
                kind: Kind::Take,
                body: TakeBody { item: item.hash() }.to_value().expect("take"),
            },
        )
        .expect("take is stored");
    let wait = if version >= V7 {
        store
            .append_local(
                &signer(MINA),
                Draft {
                    actor: Actor::Agent,
                    at_ms: 9,
                    kind: Kind::ApprovalWait,
                    body: ApprovalWaitBody {
                        id: "req-1".to_owned(),
                        class: WaitClass::Ordinary,
                    }
                    .to_value()
                    .expect("wait body"),
                },
            )
            .expect("wait is stored")
            .hash()
    } else {
        item.hash()
    };
    drop(store);
    World {
        room: genesis.room_id(),
        kira,
        mina,
        joon,
        wait,
    }
}

/// What the waiting host's brain was asked, by whom, and what its own standing said.
type Call = (PeerId, &'static str, Result<(), FallbackRefusal>);

#[derive(Default)]
struct Asked(parking_lot::Mutex<Vec<Call>>);

/// The waiting host's brain: judges every request by its own host's standing, with its own
/// clock, before it releases anything; the "call" is a sentinel.
struct Recorder {
    host: Arc<RoomHost>,
    clock: Arc<MockClock>,
    asked: Arc<Asked>,
}

#[async_trait]
impl FallbackBackend for Recorder {
    async fn detail(
        &self,
        signer: &PeerId,
        room: &RoomId,
        wait: EntryHash,
    ) -> Result<PrivateOffer, FallbackRefusal> {
        let standing = self.host.approval_standing(room, signer, self.clock.now());
        self.asked
            .0
            .lock()
            .push((signer.clone(), "detail", standing));
        standing?;
        Ok(PrivateOffer {
            room: *room,
            wait,
            detail: Detail::Exact {
                text: PrivateText::new("Write {\"content\":\"SENTINEL\"}"),
                offer: "0123456789abcdef".to_owned(),
            },
        })
    }

    async fn answer(
        &self,
        signer: &PeerId,
        room: &RoomId,
        _wait: EntryHash,
        _choice: RoomAnswer,
    ) -> Result<(), FallbackRefusal> {
        let standing = self.host.approval_standing(room, signer, self.clock.now());
        self.asked
            .0
            .lock()
            .push((signer.clone(), "answer", standing));
        standing
    }
}

fn permit(host: &Host, room: RoomId, on: bool) {
    host.host
        .apply(
            &lease(),
            "session-mina",
            RoomAction::SetFallbackPermission { room, on },
        )
        .expect("the setting is written");
}

/// Poll, with the hosts' loops run between looks, until `look` holds.
async fn until(hosts: &[&Host], mut look: impl FnMut() -> bool) {
    for _ in 0..200 {
        if look() {
            return;
        }
        quiesce(hosts).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(look(), "the hosts converge");
}

async fn rig(version: u16) -> (World, Host, Host, Host, Arc<Asked>) {
    let w = world(version);
    let (kira, mina, joon) = (
        boot(&w.kira).await,
        boot(&w.mina).await,
        boot(&w.joon).await,
    );
    introduce(&[&kira, &mina, &joon]).await;
    // The room is opened on Mina's host now, at its clock's start: that is when the condition
    // begins to be counted there.
    mina.host
        .read_room(&w.room, |_| ())
        .expect("the room opens");
    let asked = Arc::new(Asked::default());
    assert!(mina.approvals.bind_backend(Arc::new(Recorder {
        host: Arc::clone(&mina.host),
        clock: Arc::clone(&mina.clock),
        asked: Arc::clone(&asked),
    })));
    start_all(&[&kira, &mina, &joon]).await;
    quiesce(&[&kira, &mina, &joon]).await;
    (w, kira, mina, joon, asked)
}

async fn stop3(kira: Host, mina: Host, joon: Host) {
    kira.stop().await;
    mina.stop().await;
    joon.stop().await;
}

fn waits_seen(host: &Host, room: &RoomId) -> usize {
    host.host
        .read_room(room, |store| store.projected().approval_waits().len())
        .unwrap_or(0)
}

/// W1 and the record of W2: Mina's setting is hers alone, on her host and in the record every
/// host folds alike; the wait she published is on every host with its ID and class.
#[tokio::test]
async fn the_permission_and_the_wait_fold_alike_on_every_host() {
    in_time(async {
        let (w, kira, mina, joon, _asked) = rig(V7).await;
        assert!(
            !mina.host.local_fallback_on(&w.room),
            "a room starts with the fallback off"
        );
        permit(&mina, w.room, true);
        let all = [&kira, &mina, &joon];
        until(&all, || {
            all.iter().all(|host| {
                waits_seen(host, &w.room) == 1
                    && host
                        .host
                        .read_room(&w.room, |store| {
                            store.projected().fallback_allowed(&peer_of(MINA))
                        })
                        .unwrap_or(false)
            })
        })
        .await;
        for host in all {
            host.host
                .read_room(&w.room, |store| {
                    let projection = store.projected();
                    assert!(
                        !projection.fallback_allowed(&peer_of(JOON)),
                        "Joon never wrote one"
                    );
                    assert!(!projection.fallback_allowed(&peer_of(KIRA)));
                    let wait = &projection.approval_waits()[0];
                    assert_eq!(
                        (wait.id.as_str(), wait.class),
                        ("req-1", WaitClass::Ordinary)
                    );
                    assert_eq!(wait.entry, w.wait);
                })
                .expect("held");
        }
        assert!(mina.host.local_fallback_on(&w.room));
        assert!(
            !joon.host.local_fallback_on(&w.room) && !kira.host.local_fallback_on(&w.room),
            "no other member's switch moved"
        );
        stop3(kira, mina, joon).await;
    })
    .await;
}

/// W3 and W4: the creator's request is judged by the waiting host's own clock. The creator's
/// clock being far ahead opens nothing; the waiting host's own 1,800 s does. Anyone but the
/// creator is refused by the waiting host before it releases a thing.
#[tokio::test]
async fn the_waiting_host_judges_with_its_own_clock_and_only_for_the_creator() {
    in_time(async {
        let (w, kira, mina, joon, asked) = rig(V7).await;
        permit(&mina, w.room, true);
        let all = [&kira, &mina, &joon];
        until(&all, || waits_seen(&kira, &w.room) == 1).await;

        // Kira's own clock is hours ahead; Mina's has seen no time at all.
        kira.clock.advance(Duration::from_secs(5 * 3_600));
        assert_eq!(
            kira.approvals.review(w.room, w.wait).await.unwrap_err(),
            FallbackRefusal::TooSoon,
            "the creator's clock decides nothing"
        );
        mina.clock.advance(Duration::from_secs(1_799));
        assert_eq!(
            kira.approvals.review(w.room, w.wait).await.unwrap_err(),
            FallbackRefusal::TooSoon,
            "1,799 s on the waiting host's own clock"
        );
        mina.clock.advance(Duration::from_secs(1));
        let offer = kira
            .approvals
            .review(w.room, w.wait)
            .await
            .expect("1,800 s on its own clock");
        assert!(matches!(offer.detail, Detail::Exact { .. }));

        // A deny of the exact wait needs no detail.
        assert_eq!(
            kira.approvals
                .submit(w.room, w.wait, &RoomAnswer::Deny)
                .await
                .expect("a deny the waiting host accepted"),
            FallbackOutcome::Deny
        );

        // Joon sends the same request by hand, as a member's host could: refused by Mina's
        // standing, before the call.
        let ask = RoomRequest {
            version: V7,
            room: w.room,
            to: peer_of(MINA),
            op: RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait: w.wait }),
        };
        let route = joon.link.route(&ask).await.expect("a route to Mina");
        let _ = joon.link.send(&route, ask).await;
        until(&all, || {
            asked
                .0
                .lock()
                .iter()
                .any(|(who, _, _)| *who == peer_of(JOON))
        })
        .await;
        let calls = asked.0.lock().clone();
        let joon_calls: Vec<_> = calls
            .iter()
            .filter(|(who, _, _)| *who == peer_of(JOON))
            .collect();
        assert!(
            joon_calls
                .iter()
                .all(|(_, _, standing)| *standing == Err(FallbackRefusal::NotCreator)),
            "{joon_calls:?}"
        );
        assert!(
            calls
                .iter()
                .filter(|(who, _, _)| *who == peer_of(KIRA))
                .all(|(_, _, standing)| standing.is_ok()
                    || *standing == Err(FallbackRefusal::TooSoon)),
            "{calls:?}"
        );
        stop3(kira, mina, joon).await;
    })
    .await;
}

/// W1: the permission is Mina's to give: with it off, the creator is refused whatever the time.
#[tokio::test]
async fn with_the_permission_off_nothing_is_asked_of_the_waiting_host_that_helps() {
    in_time(async {
        let (w, kira, mina, joon, _asked) = rig(V7).await;
        let all = [&kira, &mina, &joon];
        until(&all, || waits_seen(&kira, &w.room) == 1).await;
        mina.clock.advance(Duration::from_secs(10_000));
        assert_eq!(
            kira.approvals.review(w.room, w.wait).await.unwrap_err(),
            FallbackRefusal::PermissionOff
        );
        // Turned on in the record and not on this host (as after a rebind): still off.
        permit(&mina, w.room, true);
        mina.clock.advance(Duration::from_secs(1));
        until(&all, || {
            kira.host
                .read_room(&w.room, |store| {
                    store.projected().fallback_allowed(&peer_of(MINA))
                })
                .unwrap_or(false)
        })
        .await;
        assert!(kira.approvals.review(w.room, w.wait).await.is_ok());
        permit(&mina, w.room, false);
        assert_eq!(
            kira.approvals.review(w.room, w.wait).await.unwrap_err(),
            FallbackRefusal::PermissionOff,
            "revoked here before it replicates"
        );
        stop3(kira, mina, joon).await;
    })
    .await;
}

/// A room of version 6 has none of it: no wait, no permission, no frame.
#[tokio::test]
async fn a_room_of_version_six_keeps_the_old_rules() {
    in_time(async {
        let w = world(6);
        let (kira, mina) = (boot(&w.kira).await, boot(&w.mina).await);
        introduce(&[&kira, &mina]).await;
        start_all(&[&kira, &mina]).await;
        assert!(
            Profile::for_genesis(6)
                .expect("served")
                .kinds()
                .iter()
                .all(|kind| !matches!(kind, Kind::ApprovalWait | Kind::FallbackPermission))
        );
        assert!(
            kira.approvals.review(w.room, w.wait).await.is_err(),
            "nothing is asked in a room of version 6"
        );
        let refused = mina.host.apply(
            &lease(),
            "session-mina",
            RoomAction::SetFallbackPermission {
                room: w.room,
                on: true,
            },
        );
        assert!(refused.is_err(), "version 6 has no permission to write");
        kira.stop().await;
        mina.stop().await;
    })
    .await;
}

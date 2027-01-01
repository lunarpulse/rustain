//! A join the record voids after its invitee landed (RR-288-2, review finding F-6): a
//! co-operator partitioned from the withdrawal of its role confirms a join; every host that holds
//! the withdrawal voids it, but the invitee's own copy holds the join's past and nothing after
//! it, so it would show the join for good. The inviter's host hands the invitee the invalidator
//! and what it rests on, as a removal is handed to the member it removes, and the invitee's own
//! fold then refuses it.
//!
//! Five hosts over real stores, books, join halves and sync halves, on the in-process network of
//! `join_tests`: Kira (1) creates a version 3 room, Mina (2) is appointed co-operator, Joon (4)
//! is admitted by Kira, Pearl (3) is invited by Mina while Mina's host has not seen the
//! withdrawal Kira wrote.

use serde_json::json;

use super::super::super::authority_tests::{Room3, coop_body};
use super::super::super::fold::{Role, Void};
use super::super::super::tests::text;
use super::*;

struct Rig {
    net: Arc<Net>,
    kira: Node,
    mina: Node,
    pearl: Node,
    joon: Node,
    room: RoomId,
}

fn write(node: &Node, room: &RoomId, kind: Kind, body: Value) -> VerifiedEntry {
    let mut made = None;
    node.host
        .with_room_mut(room, |store| {
            made = Some(store.append_local(
                &node.signer,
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

/// One pass of every sync half, a few times, the hosts' clocks moving past the backoffs.
async fn exchange(nodes: &[&Node]) {
    for _ in 0..4 {
        for node in nodes {
            node.clock.advance(Duration::from_secs(61));
        }
        for _ in 0..4 {
            for node in nodes {
                node.ops.sync().cycle().await;
                node.ops.sync().settled().await;
            }
        }
    }
}

fn pair_all(nodes: &[&Node]) {
    for one in nodes {
        for other in nodes {
            if one.peer != other.peer {
                one.pairs.pair(&other.signer);
            }
        }
    }
}

fn status(node: &Node, room: &RoomId, entry: &EntryHash) -> Option<EntryStatus> {
    node.host
        .read_room(room, |store| store.projected().status(entry))
        .expect("the room is held")
}

fn is_current(node: &Node, room: &RoomId, whom: &PeerId) -> bool {
    node.members(room).contains(whom)
}

fn role_of(node: &Node, room: &RoomId, whom: &PeerId) -> Option<Role> {
    node.host
        .read_room(room, |store| store.projected().role_of(whom))
        .expect("the room is held")
}

fn hand_of(node: &Node, invite: &EntryHash) -> VoidHand {
    node.book
        .sent_one(invite)
        .expect("the book reads")
        .expect("the row is there")
        .hand
}

/// Kira's room with Mina appointed co-operator and Joon admitted, all holding it; nobody has
/// invited Pearl.
async fn rig() -> Rig {
    let net = Arc::new(Net::default());
    let kira = Node::new(&net, 1);
    let mina = Node::new(&net, 2);
    let pearl = Node::new(&net, 3);
    let joon = Node::new(&net, 4);
    pair_all(&[&kira, &mina, &pearl, &joon]);
    let scene = Room3::new();
    RoomStore::create(kira.data.path(), "session-kira", &scene.genesis).expect("room is created");
    let room = scene.room();
    joined(&kira, &mina, &room).await;
    write(&kira, &room, Kind::CoopAppoint, coop_body(&mina.peer));
    let invite = kira.offer(&room, &joon).await;
    settle(&[&kira, &joon]).await;
    joon.join
        .accept(&invite, "session-joon", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&kira, &joon]).await;
    exchange(&[&kira, &mina, &joon]).await;
    assert_eq!(
        role_of(&mina, &room, &mina.peer),
        Some(Role::CoOperator),
        "premise: Mina learned of her appointment"
    );
    Rig {
        net,
        kira,
        mina,
        pearl,
        joon,
        room,
    }
}

/// Mina invites Pearl and Pearl accepts; the join is confirmed and landed.
async fn pearl_joins(rig: &Rig) -> EntryHash {
    let invite = rig.mina.offer(&rig.room, &rig.pearl).await;
    settle(&[&rig.mina, &rig.pearl]).await;
    rig.pearl
        .join
        .accept(&invite, "session-pearl", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&rig.mina, &rig.pearl]).await;
    assert_eq!(rig.pearl.received_state(&invite), ReceivedState::Joined);
    invite
}

/// A review of the join half, run as the daemon's loop would after a change of the record.
async fn review(node: &Node) {
    node.join.work();
    node.join.tick().await;
    settle(&[node]).await;
}

#[tokio::test]
async fn an_invitee_of_a_join_a_partitioned_co_operator_confirmed_is_refused_on_every_host() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);

    // Kira takes Mina's role back; Mina's host, cut off, does not see it. Mina confirms a join.
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = mina
        .entries(&room, Kind::Join)
        .into_iter()
        .find(|entry| entry.entry().author == mina.peer)
        .expect("the join Mina wrote for Pearl");
    assert!(
        is_current(pearl, &room, &pearl.peer) && is_current(mina, &room, &pearl.peer),
        "premise: where the withdrawal is not known the join stands"
    );
    pearl.post_entry(&room, "before the withdrawal reached anybody");

    // The partition heals: the withdrawal reaches Mina, and every host that holds it voids the
    // join. Pearl's own copy cannot, and is not a member of anybody's exchange any more.
    exchange(&[kira, mina, joon]).await;
    for host in [kira, mina, joon] {
        assert!(
            matches!(
                status(host, &room, &join.hash()),
                Some(EntryStatus::Void(Void {
                    reason: VoidReason::CoopWithdrawn,
                    by: Some(by),
                })) if by == withdrawal.hash()
            ),
            "the join is void where the withdrawal is held"
        );
        assert!(!is_current(host, &room, &pearl.peer));
    }
    assert!(
        is_current(pearl, &room, &pearl.peer),
        "the baseline of the defect: nothing tells Pearl yet"
    );
    assert_eq!(hand_of(mina, &invite), VoidHand::Unseen);

    // Mina's host sees its join void, writes the duty down and hands the invalidator over.
    review(mina).await;
    assert_eq!(hand_of(mina, &invite), VoidHand::Taken);
    assert!(net_pushes(&rig.net, pearl) > 0);
    assert!(
        pearl
            .host
            .read_room(&room, |store| store.set().get(&withdrawal.hash()).is_some())
            .expect("held"),
        "Pearl holds the withdrawal"
    );
    review(pearl).await;
    assert!(
        !is_current(pearl, &room, &pearl.peer),
        "Pearl is not joined"
    );
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
    // She cannot post as a member, and what she wrote while she believed herself one is void.
    let refused = pearl.host.with_room_mut(&room, |store| {
        store
            .append_local(
                &pearl.signer,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 6,
                    kind: Kind::Chat,
                    body: text("after the refusal"),
                },
            )
            .map(|_| ())
    });
    assert!(refused.is_err(), "no post as a member: {refused:?}");
    let valid = pearl
        .host
        .read_room(&room, |store| {
            store
                .projected()
                .posts()
                .iter()
                .filter(|post| post.status == EntryStatus::Valid)
                .count()
        })
        .expect("held");
    assert_eq!(valid, 0, "what Pearl wrote as a member is void");

    // Nothing more is owed or sent, and a join that stands is untouched.
    let pushes = net_pushes(&rig.net, pearl);
    review(mina).await;
    review(pearl).await;
    assert_eq!(net_pushes(&rig.net, pearl), pushes, "the duty is paid");
    for host in [kira, mina, joon] {
        assert!(is_current(host, &room, &joon.peer), "a valid join stays");
        assert!(!is_current(host, &room, &pearl.peer));
    }
    assert_eq!(
        joon.received_state(&joon_invite(kira, &room)),
        ReceivedState::Joined
    );
    assert_eq!(hand_of(kira, &joon_invite(kira, &room)), VoidHand::Unseen);
}

fn net_pushes(net: &Net, to: &Node) -> usize {
    net.count(&to.peer, "push")
}

fn joon_invite(kira: &Node, room: &RoomId) -> EntryHash {
    kira.book
        .read()
        .expect("book reads")
        .sent
        .iter()
        .find(|row| row.room == *room && row.to == peer(&signer(4)))
        .expect("Kira invited Joon")
        .hash
}

impl Node {
    fn post_entry(&self, room: &RoomId, words: &str) -> VerifiedEntry {
        write(self, room, Kind::Chat, text(words))
    }
}

#[tokio::test]
async fn an_invitee_that_is_offline_is_handed_the_withdrawal_after_a_restart_of_the_inviter() {
    let rig = rig().await;
    let (kira, joon, pearl, room) = (&rig.kira, &rig.joon, &rig.pearl, rig.room);
    let mut mina = rig.mina;
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = mina.offer(&room, pearl).await;
    settle(&[&mina, pearl]).await;
    pearl
        .join
        .accept(&invite, "session-pearl", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&mina, pearl]).await;
    exchange(&[kira, &mina, joon]).await;

    // Pearl's host is down when the duty falls due: the push fails, the duty stays written.
    rig.net.take_down(&pearl.peer);
    review(&mina).await;
    assert_eq!(hand_of(&mina, &invite), VoidHand::Owed);
    assert!(is_current(pearl, &room, &pearl.peer));

    // The inviter's host restarts; Pearl is back. The duty is found again in the book.
    mina.restart();
    rig.net.bring_up(&pearl.peer);
    assert_eq!(
        hand_of(&mina, &invite),
        VoidHand::Owed,
        "it survives a restart"
    );
    review(&mina).await;
    assert_eq!(hand_of(&mina, &invite), VoidHand::Taken);
    assert!(
        pearl
            .host
            .read_room(&room, |store| store.set().get(&withdrawal.hash()).is_some())
            .expect("held")
    );
    review(pearl).await;
    assert!(!is_current(pearl, &room, &pearl.peer));
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

#[tokio::test]
async fn a_join_of_a_co_operator_whose_role_stands_hands_nothing_to_its_invitee() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    let invite = pearl_joins(&rig).await;
    exchange(&[kira, mina, joon]).await;
    let pushes = net_pushes(&rig.net, pearl);
    review(mina).await;
    review(pearl).await;
    assert_eq!(hand_of(mina, &invite), VoidHand::Unseen);
    assert_eq!(
        net_pushes(&rig.net, pearl),
        pushes,
        "nothing is handed over"
    );
    assert_eq!(pearl.received_state(&invite), ReceivedState::Joined);
    for host in [kira, mina, pearl, joon] {
        assert!(is_current(host, &room, &pearl.peer), "the join stands");
    }
}

#[tokio::test]
async fn a_record_change_wakes_a_quiet_review_and_the_loop_hands_over_and_refuses_unasked() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    // Both join halves go quiet: nothing is in flight for them.
    mina.join.tick().await;
    pearl.join.tick().await;
    assert!(
        !mina.join.active.load(Ordering::SeqCst),
        "Mina's review is quiet"
    );
    assert!(
        !pearl.join.active.load(Ordering::SeqCst),
        "Pearl's review is quiet"
    );

    let loops = [
        tokio::spawn(RoomJoin::run(Arc::downgrade(&mina.join))),
        tokio::spawn(RoomJoin::run(Arc::downgrade(&pearl.join))),
    ];
    // The withdrawal reaches Mina by the ordinary exchange: that is all that happens.
    exchange(&[kira, mina, joon]).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while pearl.received_state(&invite) == ReceivedState::Joined {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the loops hand it over and refuse it");
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
    assert!(!is_current(pearl, &room, &pearl.peer));
    for running in loops {
        running.abort();
    }
}

#[test]
fn a_book_written_before_the_duty_existed_reads_as_unseen() {
    let row = StoredSent {
        hash: EntryHash::from_hash(Hash32::of(b"row")),
        to: peer(&signer(2)),
        room: Scene::new().room(),
        version: 3,
        deadline: Deadline::after(&some_time()).expect("a clock"),
        state: SentState::Joined {
            join: EntryHash::from_hash(Hash32::of(b"join")),
        },
        notified: false,
        at_ms: None,
        terms: None,
        changed: ChangedTerms::default(),
        hand: VoidHand::Owed,
    };
    let mut value = serde_json::to_value(&row).expect("a row encodes");
    assert_eq!(value["hand"], json!("owed"));
    value.as_object_mut().expect("an object").remove("hand");
    let old: StoredSent = serde_json::from_value(value).expect("an old row reads");
    assert_eq!(old.hand, VoidHand::Unseen);
}

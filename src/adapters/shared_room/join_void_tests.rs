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
use super::super::super::invites::{BookFile, MAX_HANDS};
use super::super::super::tests::{remove_body, text};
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

/// The duties this host has written down.
fn hands(node: &Node) -> Vec<StoredHand> {
    node.book.read().expect("the book reads").hands
}

/// How far the duty of `join` has got on this host; `None` when none is written down.
fn hand_of(node: &Node, join: &EntryHash) -> Option<VoidHand> {
    hands(node)
        .into_iter()
        .find(|held| held.join == *join)
        .map(|held| held.state)
}

/// The join `author` wrote in the copy `node` holds of `room`.
fn join_by(node: &Node, room: &RoomId, author: &Node) -> EntryHash {
    node.entries(room, Kind::Join)
        .into_iter()
        .find(|entry| entry.entry().author == author.peer)
        .expect("the join the author wrote")
        .hash()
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
    assert_eq!(hand_of(mina, &join.hash()), None);

    // Mina's host sees its join void, writes the duty down and hands the invalidator over.
    review(mina).await;
    assert_eq!(hand_of(mina, &join.hash()), Some(VoidHand::Taken));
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
    assert!(hands(kira).is_empty(), "a join that stands owes nothing");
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
    let join = join_by(&mina, &room, &mina);

    // Pearl's host is down when the duty falls due: the push fails, the duty stays written.
    rig.net.take_down(&pearl.peer);
    review(&mina).await;
    assert_eq!(hand_of(&mina, &join), Some(VoidHand::Owed));
    assert!(is_current(pearl, &room, &pearl.peer));

    // The inviter's host restarts; Pearl is back. The duty is found again in the book.
    mina.restart();
    rig.net.bring_up(&pearl.peer);
    assert_eq!(
        hand_of(&mina, &join),
        Some(VoidHand::Owed),
        "it survives a restart"
    );
    review(&mina).await;
    assert_eq!(hand_of(&mina, &join), Some(VoidHand::Taken));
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
    assert!(hands(mina).is_empty(), "no duty is written down");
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
fn a_book_written_before_the_duty_existed_owes_nothing() {
    let mut value = serde_json::to_value(BookFile::default()).expect("a book encodes");
    assert_eq!(value["hands"], json!([]));
    value.as_object_mut().expect("an object").remove("hands");
    let old: BookFile = serde_json::from_value(value).expect("an old book reads");
    assert!(old.hands.is_empty());
    let row = StoredHand {
        join: EntryHash::from_hash(Hash32::of(b"join")),
        by: EntryHash::from_hash(Hash32::of(b"by")),
        invite: EntryHash::from_hash(Hash32::of(b"invite")),
        room: Scene::new().room(),
        to: peer(&signer(2)),
        version: 3,
        state: VoidHand::Owed,
    };
    let mut book = BookFile::default();
    assert!(book.owe_hand(row.clone()).expect("written"));
    assert!(
        !book.owe_hand(row.clone()).expect("read"),
        "written down once"
    );
    let mut taken = row.clone();
    taken.state = VoidHand::Taken;
    book.hands[0] = taken;
    let mut moved = row;
    moved.by = EntryHash::from_hash(Hash32::of(b"another"));
    assert!(book.owe_hand(moved).expect("rewritten"));
    assert_eq!(
        book.hands[0].state,
        VoidHand::Owed,
        "what was taken is not what the record says now"
    );
}

/// Wait until `done` holds; the hang guard is the only clock.
async fn until(done: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the awaited state came");
}

/// Whether the hand-over of `join` on `node` waits on its backoff.
fn waits(node: &Node, join: &EntryHash) -> bool {
    node.join
        .schedule
        .lock()
        .get(&Job::Hand(*join))
        .is_some_and(|slot| slot.next.is_some())
}

async fn later(nodes: &[&Node]) {
    for node in nodes {
        node.clock.advance(Duration::from_secs(3_600));
    }
}

/// F1: the withdrawal is pushed while Pearl has no room yet (the proof of her join has not
/// reached her), so she refuses the push as any non-member does. That refusal is no receipt: the
/// proof reaches her later, she lands from it, and the duty is still owed when she has.
#[tokio::test]
async fn a_push_refused_before_the_invitee_has_landed_leaves_the_duty_owed() {
    let rig = rig().await;
    let (kira, mina, pearl, room) = (&rig.kira, &rig.mina, &rig.pearl, rig.room);
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = mina.offer(&room, pearl).await;
    settle(&[mina, pearl]).await;
    // The proof of Pearl's join is lost on its way: she holds no room.
    rig.net.lose_next(&pearl.peer, "result");
    pearl
        .join
        .accept(&invite, "session-pearl", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[mina, pearl]).await;
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Waiting,
        "premise: the proof has not reached Pearl"
    );

    // Mina learns of the withdrawal, and her join worker pushes it to a host with no room.
    mina.host
        .ingest(&room, withdrawal.clone())
        .expect("Mina learns of it");
    let join = join_by(mina, &room, mina);
    review(mina).await;
    assert!(
        rig.net.count(&pearl.peer, "push") > 0,
        "premise: the push was tried"
    );
    assert_eq!(
        hand_of(mina, &join),
        Some(VoidHand::Owed),
        "a refusal from a host with no room is not a receipt"
    );

    // Pearl asks again; the proof reaches her and she lands from it: the join still looks valid
    // on her copy.
    later(&[pearl]).await;
    review(pearl).await;
    settle(&[mina, pearl]).await;
    assert_eq!(pearl.received_state(&invite), ReceivedState::Joined);
    assert!(is_current(pearl, &room, &pearl.peer));

    // The duty is paid on its next attempt, now that she can take it.
    later(&[mina]).await;
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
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

/// F1: a pairing that is gone reaches nobody. The duty waits for it and is paid when it is back;
/// it is not written off.
#[tokio::test]
async fn a_duty_with_no_pairing_waits_for_the_pairing_and_is_paid_when_it_returns() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    exchange(&[kira, mina, joon]).await;

    mina.pairs.revoke(&pearl.signer);
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Owed));
    later(&[mina]).await;
    review(mina).await;
    assert_eq!(
        hand_of(mina, &join),
        Some(VoidHand::Owed),
        "nothing was delivered, so nothing is paid"
    );
    assert!(is_current(pearl, &room, &pearl.peer));

    mina.pairs.pair(&pearl.signer);
    later(&[mina]).await;
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    review(pearl).await;
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

fn filler(room: &RoomId, at: u8, state: SentState, now: &ClockReading) -> StoredSent {
    StoredSent {
        hash: EntryHash::from_hash(Hash32::of(&[at])),
        to: peer(&signer(9)),
        room: *room,
        version: 3,
        deadline: Deadline::after(now).expect("a clock"),
        state,
        notified: true,
        at_ms: None,
        terms: None,
        changed: ChangedTerms::default(),
    }
}

/// F2: the invite book holds 64 rows and forgets the oldest settled one to make room. Mina's
/// `Joined` row of Pearl is that row when she issues her next invite, before anything has told
/// her the join is void; the record still finds the join when the withdrawal reaches her.
#[tokio::test]
async fn a_join_whose_row_a_full_book_forgot_is_still_handed_over_once_the_record_voids_it() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    let lena = Node::new(&rig.net, 5);
    pair_all(&[mina, &lena]);
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    mina.book
        .update(|file| {
            for at in 0..63 {
                file.add_sent(filler(&room, at, SentState::Expired, &mina.mono.reading()))?;
            }
            Ok(((), true))
        })
        .expect("the book fills");

    mina.offer(&room, &lena).await;
    assert!(
        mina.book
            .sent_one(&invite)
            .expect("the book reads")
            .is_none(),
        "premise: the new invite took the place of Pearl's row"
    );

    exchange(&[kira, mina, joon]).await;
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    review(pearl).await;
    assert!(!is_current(pearl, &room, &pearl.peer));
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

/// F2: the withdrawal is known and the row is forgotten before the duty was ever written down,
/// and the host restarts. The production loop finds the join in the record.
#[tokio::test]
async fn a_forgotten_row_and_a_restart_cost_the_invitee_nothing() {
    let rig = rig().await;
    let (kira, pearl, joon, room) = (&rig.kira, &rig.pearl, &rig.joon, rig.room);
    let mut mina = rig.mina;
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = mina.offer(&room, pearl).await;
    settle(&[&mina, pearl]).await;
    pearl
        .join
        .accept(&invite, "session-pearl", tokens(5_000))
        .await
        .expect("accepted");
    settle(&[&mina, pearl]).await;
    exchange(&[kira, &mina, joon]).await;
    mina.book
        .update(|file| {
            file.sent.retain(|row| row.hash != invite);
            Ok(((), true))
        })
        .expect("the row is forgotten");
    assert!(hands(&mina).is_empty(), "premise: nothing is written down");

    mina.restart();
    mina.join.work();
    let loops = [
        tokio::spawn(RoomJoin::run(Arc::downgrade(&mina.join))),
        tokio::spawn(RoomJoin::run(Arc::downgrade(&pearl.join))),
    ];
    until(|| pearl.received_state(&invite) != ReceivedState::Joined).await;
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
    assert!(!is_current(pearl, &room, &pearl.peer));
    for running in loops {
        running.abort();
    }
}

/// F2: a duty that is owed pins no row of the invite book: a full book whose only settled row is
/// that of an owed duty takes the next invite (the row goes), where holding the row would refuse
/// it after its entry was signed; the duty stays written down.
#[test]
fn an_owed_duty_pins_no_row_of_a_full_book() {
    let now = some_time();
    let room = Scene::new().room();
    let mut book = BookFile::default();
    book.add_sent(filler(&room, 0, SentState::Expired, &now))
        .expect("room");
    book.owe_hand(StoredHand {
        join: EntryHash::from_hash(Hash32::of(b"join")),
        by: EntryHash::from_hash(Hash32::of(b"by")),
        invite: EntryHash::from_hash(Hash32::of(&[0])),
        room,
        to: peer(&signer(9)),
        version: 3,
        state: VoidHand::Owed,
    })
    .expect("written");
    // 63 invites wait for an answer; the settled row of the duty is the 64th.
    for at in 1..64 {
        book.add_sent(filler(&room, at, SentState::Offered, &now))
            .expect("room");
    }
    assert_eq!(book.sent.len(), MAX_SENT);
    book.add_sent(filler(&room, 64, SentState::Offered, &now))
        .expect("the settled row goes, owed or not");
    assert_eq!(book.sent.len(), MAX_SENT);
    assert!(
        book.sent
            .iter()
            .all(|row| row.hash != EntryHash::from_hash(Hash32::of(&[0])))
    );
    assert_eq!(book.hands.len(), 1, "the duty stays");
    assert_eq!(book.hands[0].state, VoidHand::Owed);
    assert!(
        book.add_sent(filler(&room, 65, SentState::Offered, &now))
            .is_err(),
        "a book of 64 waiting invites is full"
    );
}

/// F4: Pearl has landed; the creator withdraws Mina's role and removes her, neither having seen
/// Pearl's join. Both reach Mina together. Mina is no member on her own copy, and she is the
/// only host that holds Pearl's join and its void.
#[tokio::test]
async fn a_host_its_own_copy_removed_still_hands_over_the_join_it_wrote() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    write(kira, &room, Kind::Remove, remove_body(&mina.peer));
    exchange(&[kira, mina, joon]).await;
    assert!(
        !is_current(mina, &room, &mina.peer),
        "premise: Mina's copy removed her"
    );
    assert!(
        is_current(pearl, &room, &pearl.peer) && is_current(pearl, &room, &mina.peer),
        "premise: Pearl's copy still counts Mina a member and herself joined"
    );

    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    assert!(
        pearl
            .host
            .read_room(&room, |store| store.set().get(&withdrawal.hash()).is_some())
            .expect("held"),
        "Pearl holds the withdrawal"
    );
    review(pearl).await;
    assert!(!is_current(pearl, &room, &pearl.peer));
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

/// F6: the review looks at the rooms a host has a join in, when their record changes, and at no
/// other; and a duty that waits on its backoff is slept to, not looked at every second.
#[tokio::test]
async fn traffic_in_a_room_the_host_holds_no_join_in_wakes_no_review() {
    let rig = rig().await;
    let (kira, joon, room) = (&rig.kira, &rig.joon, rig.room);
    let other = Scene::new();
    kira.create(&other, "session-kira-other");
    let elsewhere = other.room();
    assert_ne!(elsewhere, room);
    // The start's look at every room is over.
    review(kira).await;
    assert!(!kira.join.gather(), "nothing is left to look at");
    assert!(!kira.join.active.load(Ordering::SeqCst));

    for words in ["one", "two", "three"] {
        write(kira, &elsewhere, Kind::Chat, text(words));
    }
    assert!(
        !kira.join.gather(),
        "posts in a room with no join of Kira's wake nothing"
    );
    write(
        kira,
        &room,
        Kind::Chat,
        text("in the room of a join Kira wrote"),
    );
    assert!(kira.join.gather(), "a post where Kira wrote a join does");
    // A host that holds a joined card looks at the room of it too.
    joon.join.tick().await;
    assert!(!joon.join.gather());
    write(
        joon,
        &room,
        Kind::Chat,
        text("in the room Joon was invited to"),
    );
    assert!(joon.join.gather());
}

#[tokio::test]
async fn an_owed_duty_is_slept_to_on_its_backoff_and_keeps_the_review_quiet() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    exchange(&[kira, mina, joon]).await;
    rig.net.take_down(&pearl.peer);
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Owed));
    assert!(waits(mina, &join));
    assert!(
        !mina.join.active.load(Ordering::SeqCst),
        "an owed duty is not a reason to look at the book every second"
    );
    assert!(
        mina.join.next_retry().is_some(),
        "the loop sleeps to the backoff of the duty"
    );
}

/// F3, accepted by the owner (2027-01-01): a hand-over may carry room posts the invitee had not
/// held, sent only to the invitee the co-operator invited and confirmed. The
/// objects a hand-over puts on the wire are the withdrawal and every cause of it Pearl's own
/// copy lacks, which includes what the creator wrote in the room after Pearl's join was
/// confirmed and that Pearl never held. Pearl's copy after the hand-over holds exactly those
/// and nothing else.
#[tokio::test]
async fn the_hand_over_sends_the_withdrawal_and_every_cause_of_it_the_invitee_lacks() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    let chat = write(
        kira,
        &room,
        Kind::Chat,
        text("what the room said without Pearl"),
    );
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    exchange(&[kira, mina, joon]).await;
    let held = |node: &Node| -> std::collections::BTreeSet<EntryHash> {
        node.host
            .read_room(&room, |store| {
                store.set().iter().map(|entry| entry.hash()).collect()
            })
            .expect("held")
    };
    let before = held(pearl);
    let sent: Vec<EntryHash> = mina
        .host
        .read_room(&room, |store| void_pushes(store, &join))
        .expect("held")
        .expect("the record voids the join")
        .1
        .into_iter()
        .flatten()
        .map(|object| verify_entry(object.as_bytes()).expect("an entry").hash())
        .collect();
    assert!(
        !before.contains(&chat.hash()),
        "premise: Pearl never held the chat"
    );
    assert_eq!(
        sent.last(),
        Some(&withdrawal.hash()),
        "the invalidator goes last"
    );
    assert!(
        sent.contains(&chat.hash()),
        "the chat is a cause of the withdrawal on the creator's chain, so it is sent"
    );
    assert_eq!(
        sent.len(),
        sent.iter().collect::<std::collections::BTreeSet<_>>().len(),
        "no object twice"
    );

    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    let after = held(pearl);
    let received: std::collections::BTreeSet<EntryHash> =
        after.difference(&before).copied().collect();
    assert_eq!(
        received,
        sent.into_iter().collect(),
        "Pearl holds exactly what the hand-over sends"
    );
}

fn forged(room: &RoomId, join: EntryHash, by: EntryHash, to: &PeerId, at: u8) -> StoredHand {
    StoredHand {
        join,
        by,
        invite: EntryHash::from_hash(Hash32::of(&[at])),
        room: *room,
        to: to.clone(),
        version: 3,
        state: VoidHand::Owed,
    }
}

/// H1: the host committed the join and the withdrawal arrived, and both notifications were
/// drained before the room was registered as one to look at. Registering it looks at it.
#[tokio::test]
async fn a_room_registered_after_its_notifications_were_drained_is_still_looked_at() {
    let rig = rig().await;
    let (kira, mina, pearl, room) = (&rig.kira, &rig.mina, &rig.pearl, rig.room);
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    review(mina).await;
    // The window: the room is not registered yet when the withdrawal is committed and drained.
    *mina.join.interest.lock() = Interest::default();
    mina.join.gather();
    *mina.join.pending.lock() = Touched::default();
    mina.host
        .ingest(&room, withdrawal)
        .expect("Mina learns of it");
    assert!(
        !mina.join.gather(),
        "premise: the drain found the room unregistered"
    );
    assert_eq!(hand_of(mina, &join), None);

    mina.join.watch_authored(&room);
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    review(pearl).await;
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

/// H2: a full duty table keeps the room pending, and the room is recorded once a slot frees.
#[tokio::test]
async fn a_room_the_full_duty_table_turned_away_is_recorded_when_a_slot_frees() {
    let rig = rig().await;
    let (kira, mina, pearl, room) = (&rig.kira, &rig.mina, &rig.pearl, rig.room);
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    let invite = pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    review(mina).await;
    let elsewhere = Scene::new().room();
    let stranger = peer(&signer(9));
    mina.book
        .update(|file| {
            for at in 0..MAX_HANDS {
                let mut hand = forged(
                    &elsewhere,
                    EntryHash::from_hash(Hash32::of(&at.to_be_bytes())),
                    EntryHash::from_hash(Hash32::of(b"by")),
                    &stranger,
                    0,
                );
                hand.invite = EntryHash::from_hash(Hash32::of(&at.to_be_bytes()));
                file.owe_hand(hand)?;
            }
            Ok(((), true))
        })
        .expect("the table fills");
    mina.host
        .ingest(&room, withdrawal)
        .expect("Mina learns of it");
    review(mina).await;
    assert_eq!(hand_of(mina, &join), None, "premise: no slot for it");

    // One duty is paid: its slot can be forgotten, and the room is looked at again unasked.
    mina.book
        .update(|file| {
            file.hands[0].state = VoidHand::Taken;
            Ok(((), true))
        })
        .expect("a duty is paid");
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
    review(pearl).await;
    assert_eq!(
        pearl.received_state(&invite),
        ReceivedState::Refused(InviteRefusal::NotAuthority)
    );
}

/// H2: a duty the record no longer owes goes even when its invitee cannot be reached.
#[tokio::test]
async fn a_duty_the_record_no_longer_owes_pins_no_slot_when_the_pairing_is_gone() {
    let rig = rig().await;
    let (mina, pearl, room) = (&rig.mina, &rig.pearl, rig.room);
    pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    mina.book
        .update(|file| {
            file.owe_hand(forged(
                &room,
                join,
                EntryHash::from_hash(Hash32::of(b"by")),
                &pearl.peer,
                1,
            ))?;
            Ok(((), true))
        })
        .expect("written");
    mina.pairs.revoke(&pearl.signer);
    review(mina).await;
    assert!(hands(mina).is_empty(), "the join stands: nothing is owed");
}

/// H4: the row names the invalidator the closure was sent for, or it is not taken.
#[tokio::test]
async fn a_duty_is_taken_only_for_the_invalidator_that_was_sent() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    let withdrawal = write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    exchange(&[kira, mina, joon]).await;
    rig.net.take_down(&pearl.peer);
    review(mina).await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Owed));
    // The row was written for another entry than the record names now.
    let other = EntryHash::from_hash(Hash32::of(b"an earlier invalidator"));
    mina.book
        .update(|file| {
            file.hands[0].by = other;
            Ok(((), true))
        })
        .expect("written");
    rig.net.bring_up(&pearl.peer);
    later(&[mina]).await;
    review(mina).await;
    assert!(
        pearl
            .host
            .read_room(&room, |store| store.set().get(&withdrawal.hash()).is_some())
            .expect("held"),
        "premise: the closure of the record was sent"
    );
    assert_eq!(
        hand_of(mina, &join),
        Some(VoidHand::Owed),
        "a row for another invalidator is not marked taken by it"
    );
}

/// H5: a retry that is in flight is not a deadline: the loop has nothing to wake for.
#[tokio::test]
async fn a_retry_in_flight_keeps_no_deadline_for_the_loop() {
    let rig = rig().await;
    let (kira, mina, pearl, joon, room) = (&rig.kira, &rig.mina, &rig.pearl, &rig.joon, rig.room);
    write(kira, &room, Kind::CoopWithdraw, coop_body(&mina.peer));
    pearl_joins(&rig).await;
    let join = join_by(mina, &room, mina);
    exchange(&[kira, mina, joon]).await;
    rig.net.take_down(&pearl.peer);
    review(mina).await;
    assert!(waits(mina, &join));
    rig.net.bring_up(&pearl.peer);
    later(&[mina]).await;
    let gate = rig.net.hold_next(&pearl.peer, "push");
    let pushes = rig.net.count(&pearl.peer, "push");
    mina.join.work();
    mina.join.tick().await;
    until(|| rig.net.count(&pearl.peer, "push") > pushes).await;
    assert_eq!(
        mina.join.next_retry(),
        None,
        "the attempt met its deadline; nothing is overdue while it is held"
    );
    gate.notify_one();
    mina.join.settled().await;
    assert_eq!(hand_of(mina, &join), Some(VoidHand::Taken));
}

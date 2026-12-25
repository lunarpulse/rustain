//! Tests of the fixes of the first review of Story 28.8 (F-1 to F-13): forks against authority
//! entries, concurrent successions and removals, who may start a feed, a reopen that does not
//! depend on file names, and the words and bounds of the writer. Each scenario with concurrent
//! entries folds every arrival order and requires one projection.

use super::act::{authority_refusal, leave_refusal};
use super::authority_tests::{Feed, Room3, V3, admit, coop_body, status_of, succession_body};
use super::evidence::{HeadRef, sign_heads, verify_heads};
use super::fold::{Phase, Role, Void};
use super::join::inviter_may_sign;
use super::local::RoomRefusal;
use super::profile::Profile;
use super::store::Arrival;
use super::tests::{Scene, permutations, remove_body, set_of, signer, terms_body, text, tokens};
use super::*;
use crate::domain::models::PeerId;

fn project(set: &VerifiedSet) -> Projection {
    fold(set, Profile::for_genesis(V3).expect("profile 3"))
}

/// Fold `base` plus `entries` inserted in every order; all orders must agree.
fn agreed(room: &Room3, base: &[&VerifiedEntry], entries: &[&VerifiedEntry]) -> Projection {
    let mut first: Option<Projection> = None;
    for order in permutations(entries) {
        let mut set = set_of(&room.genesis, base);
        for entry in order {
            set.insert(entry.clone()).expect("same room");
        }
        let projection = project(&set);
        match &first {
            None => first = Some(projection),
            Some(known) => assert_eq!(*known, projection),
        }
    }
    first.expect("at least one order")
}

fn voided(reason: VoidReason, by: &VerifiedEntry) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: Some(by.hash()),
    }))
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

fn is_equivocated(status: Option<EntryStatus>) -> bool {
    matches!(
        status,
        Some(EntryStatus::Void(Void {
            reason: VoidReason::Equivocated,
            ..
        }))
    )
}

fn state_of(projection: &Projection, peer: &PeerId) -> MemberState {
    projection
        .members()
        .iter()
        .rfind(|member| member.peer == *peer)
        .expect("a membership")
        .state
}

// ── F-1: a fork does not undo what others built on ──────────────────────────────────────────

#[test]
fn a_fork_of_a_succession_that_a_valid_authority_entry_built_on_does_not_undo_it() {
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    // Kira signs two different entries at one position: the succession and another.
    let succession = room
        .kira
        .build(&[], Kind::Succession, succession_body(&mina.peer()));
    let second = room
        .kira
        .build(&[], Kind::Chat, text("another entry at the same position"));
    room.kira.adopt(&succession);
    let appoint = mina.push(&[&succession], Kind::CoopAppoint, coop_body(&joon.peer()));
    let base = [&mina_invite, &mina_join, &joon_invite, &joon_join];

    let built_on = agreed(&room, &base, &[&succession, &second, &appoint]);
    assert_eq!(built_on.creator(), &mina.peer());
    assert_eq!(status_of(&built_on, &succession), valid());
    assert_eq!(status_of(&built_on, &appoint), valid());
    assert!(is_equivocated(status_of(&built_on, &second)));
    assert_eq!(built_on.role_of(&joon.peer()), Some(Role::CoOperator));
    assert_eq!(built_on.role_of(&room.kira.peer()), None);

    // Where nobody built on it, the fork voids it as it always did.
    let alone = agreed(&room, &base, &[&succession, &second]);
    assert_eq!(alone.creator(), &room.kira.peer());
    assert!(is_equivocated(status_of(&alone, &succession)));
}

#[test]
fn a_co_operator_who_forks_cannot_undo_a_removal_the_creator_built_on() {
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (zed, zed_invite, zed_join) = room.admit(&signer(4), "Zed");
    let appoint = room.kira.appoint(&[], &mina.peer());
    let removal = mina.build(&[&appoint], Kind::Remove, remove_body(&zed.peer()));
    let other = mina.build(&[&appoint], Kind::Chat, text("the other branch"));
    mina.adopt(&removal);
    let built_on = room.kira.push(
        &[&removal],
        Kind::Terms,
        terms_body("written after the removal", tokens(100_000)),
    );
    let base = [&mina_invite, &mina_join, &zed_invite, &zed_join, &appoint];

    let cited = agreed(&room, &base, &[&removal, &other, &built_on]);
    assert_eq!(status_of(&cited, &removal), valid());
    assert_eq!(
        state_of(&cited, &zed.peer()),
        MemberState::Removed {
            entry: removal.hash()
        }
    );
    assert!(is_equivocated(status_of(&cited, &other)));

    let uncited = agreed(&room, &base, &[&removal, &other]);
    assert!(is_equivocated(status_of(&uncited, &removal)));
    assert_eq!(state_of(&uncited, &zed.peer()), MemberState::Current);
}

// ── F-3: a succession and a concurrent removal or leave of the successor ────────────────────

#[test]
fn a_removal_of_the_successor_concurrent_with_the_succession_is_void() {
    let mut room = Room3::new();
    let (mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (mut joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    let appoint = room.kira.appoint(&[], &joon.peer());
    let succession = room.kira.succeed(&[], &mina.peer());
    let removal = joon.push(&[&appoint], Kind::Remove, remove_body(&mina.peer()));
    let base = [&mina_invite, &mina_join, &joon_invite, &joon_join, &appoint];

    let projection = agreed(&room, &base, &[&succession, &removal]);
    assert_eq!(
        status_of(&projection, &removal),
        voided(VoidReason::CreatorTarget, &succession)
    );
    assert_eq!(status_of(&projection, &succession), valid());
    assert_eq!(projection.creator(), &mina.peer());
    assert_eq!(projection.role_of(&mina.peer()), Some(Role::Creator));
}

#[test]
fn a_leave_of_the_successor_concurrent_with_the_succession_is_void() {
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let succession = room.kira.succeed(&[], &mina.peer());
    let leave = mina.leave(&[]);
    let base = [&mina_invite, &mina_join];

    let projection = agreed(&room, &base, &[&succession, &leave]);
    assert_eq!(
        status_of(&projection, &leave),
        voided(VoidReason::CreatorLeave, &succession)
    );
    assert_eq!(projection.role_of(&mina.peer()), Some(Role::Creator));
    assert_eq!(state_of(&projection, &mina.peer()), MemberState::Current);
}

// ── F-4: the creator's removal of a co-operator voids its concurrent removals ───────────────

#[test]
fn a_removed_co_operators_concurrent_removal_is_void_but_two_co_operators_do_not_void_each_other() {
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    let (zed, zed_invite, zed_join) = room.admit(&signer(4), "Zed");
    let appoint_mina = room.kira.appoint(&[], &mina.peer());
    let appoint_joon = room.kira.appoint(&[], &joon.peer());
    let base = [
        &mina_invite,
        &mina_join,
        &joon_invite,
        &joon_join,
        &zed_invite,
        &zed_join,
        &appoint_mina,
        &appoint_joon,
    ];

    // The creator removes Mina; Mina, not knowing, removes Zed.
    let by_creator = room.kira.remove(&[], &mina.peer());
    let by_mina = mina.push(&[&appoint_mina], Kind::Remove, remove_body(&zed.peer()));
    let creator_case = agreed(&room, &base, &[&by_creator, &by_mina]);
    assert_eq!(
        status_of(&creator_case, &by_mina),
        voided(VoidReason::Removed, &by_creator)
    );
    assert_eq!(state_of(&creator_case, &zed.peer()), MemberState::Current);

    // A co-operator removes Mina instead: the two removals do not void each other.
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (mut joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    let (zed, zed_invite, zed_join) = room.admit(&signer(4), "Zed");
    let appoint_mina = room.kira.appoint(&[], &mina.peer());
    let appoint_joon = room.kira.appoint(&[], &joon.peer());
    let by_joon = joon.push(&[&appoint_joon], Kind::Remove, remove_body(&mina.peer()));
    let by_mina = mina.push(&[&appoint_mina], Kind::Remove, remove_body(&zed.peer()));
    let base = [
        &mina_invite,
        &mina_join,
        &joon_invite,
        &joon_join,
        &zed_invite,
        &zed_join,
        &appoint_mina,
        &appoint_joon,
    ];
    let peers = agreed(&room, &base, &[&by_joon, &by_mina]);
    assert_eq!(status_of(&peers, &by_mina), valid());
    assert_eq!(
        state_of(&peers, &mina.peer()),
        MemberState::Removed {
            entry: by_joon.hash()
        }
    );
    assert_eq!(
        state_of(&peers, &zed.peer()),
        MemberState::Removed {
            entry: by_mina.hash()
        }
    );
}

// ── F-7: a leave is judged by the creator at its own position ───────────────────────────────

#[test]
fn a_former_creator_invited_again_may_leave_and_a_successor_may_not() {
    let mut room = Room3::new();
    let kira_signer = room.kira.signer.clone();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let succession = room.kira.succeed(&[], &mina.peer());
    let terms = room.terms.clone();
    let (invite, join) = admit(&terms, &mut mina, &[&succession], &kira_signer, "Kira");
    let mut kira_again = Feed::member(kira_signer, &join);
    let kira_leaves = kira_again.leave(&[&succession]);
    let base = [&mina_invite, &mina_join, &succession, &invite, &join];

    let projection = agreed(&room, &base, &[&kira_leaves]);
    assert_eq!(status_of(&projection, &kira_leaves), valid());
    assert_eq!(
        state_of(&projection, &room.kira.peer()),
        MemberState::Left {
            entry: kira_leaves.hash()
        }
    );
    assert_eq!(projection.creator(), &mina.peer());

    // The successor, who has written nothing of authority, is not let off the guard.
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let succession = room.kira.succeed(&[], &mina.peer());
    let leave = mina.leave(&[&succession]);
    let base = [&mina_invite, &mina_join, &succession];
    let projection = agreed(&room, &base, &[&leave]);
    assert_eq!(
        status_of(&projection, &leave),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::CreatorLeave,
            by: None
        }))
    );
    assert_eq!(projection.role_of(&mina.peer()), Some(Role::Creator));
}

// ── F-8: the creator leaves an archived room ───────────────────────────────────────────────

#[test]
fn the_creator_may_leave_once_the_room_is_archived_and_not_before() {
    let mut room = Room3::new();
    let (_, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let before = project(&set_of(&room.genesis, &[&mina_invite, &mina_join]));
    assert_eq!(
        leave_refusal(&before, true),
        Some(RoomRefusal::CreatorCannotLeave)
    );
    assert_eq!(leave_refusal(&before, false), None);

    let archive = room.kira.archive(&[]);
    let after = project(&set_of(
        &room.genesis,
        &[&mina_invite, &mina_join, &archive],
    ));
    assert!(matches!(after.phase(), Phase::Archived { .. }));
    assert_eq!(leave_refusal(&after, true), None);
}

// ── F-9 and F-11: version 1 keeps its words and its check ───────────────────────────────────

#[test]
fn a_room_without_co_operators_keeps_the_creator_only_words_and_the_creator_only_inviter() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let v1 = fold(
        &set_of(&scene.genesis, &[&invite, &join]),
        Profile::for_genesis(1).expect("version 1"),
    );
    let mina = signer(2).identity().peer_id.clone();
    assert_eq!(authority_refusal(&v1, &mina), RoomRefusal::NotCreator);

    let mut room = Room3::new();
    let (_, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let v3 = project(&set_of(&room.genesis, &[&mina_invite, &mina_join]));
    assert_eq!(authority_refusal(&v3, &mina), RoomRefusal::NotCreatorOrCoop);

    let (creator, member) = (peer(1), peer(2));
    assert!(inviter_may_sign(1, &creator, &creator));
    assert!(!inviter_may_sign(1, &member, &creator));
    assert!(inviter_may_sign(V3, &member, &creator));
}

fn peer(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

// ── F-2 and F-5: who may start a feed and attest, in any order, with a bound ────────────────

fn open_store(dir: &std::path::Path, room: &Room3) -> RoomStore {
    RoomStore::create(dir, "session-a", &room.genesis).expect("room creates");
    RoomStore::open_verified(dir, &room.room()).expect("room opens")
}

/// Kira hands the room to Mina, Mina appoints Joon, Joon admits Pearl, and Pearl's head
/// statement is kept. Reopened, the room must come back whatever the order of the feed files.
fn reopen_with(mina_seed: u8, joon_seed: u8) -> bool {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut room = Room3::new();
    let (mina, joon, pearl) = (signer(mina_seed), signer(joon_seed), signer(9));
    let (mut mina_feed, mina_invite, mina_join) = room.admit(&mina, "Mina");
    let (mut joon_feed, joon_invite, joon_join) = room.admit(&joon, "Joon");
    let succession = room.kira.succeed(&[], &mina_feed.peer());
    let appoint = mina_feed.push(
        &[&succession],
        Kind::CoopAppoint,
        coop_body(&joon_feed.peer()),
    );
    let terms = room.terms.clone();
    let (pearl_invite, pearl_join) = admit(&terms, &mut joon_feed, &[&appoint], &pearl, "Pearl");
    let mut pearl_feed = Feed::member(pearl.clone(), &pearl_join);
    let pearl_post = pearl_feed.say(&[], "hello");

    let mut store = open_store(dir.path(), &room);
    for entry in [
        &mina_invite,
        &mina_join,
        &joon_invite,
        &joon_join,
        &succession,
        &appoint,
        &pearl_invite,
        &pearl_join,
        &pearl_post,
    ] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let head = HeadRef {
        author: pearl_feed.peer(),
        membership: pearl_join.hash().as_hash().to_owned(),
        seq: pearl_post.entry().seq,
        entry: pearl_post.hash(),
    };
    let statement = verify_heads(
        sign_heads(&pearl, room.room(), vec![head], 7)
            .expect("signs")
            .as_bytes(),
    )
    .expect("verifies");
    assert!(
        store
            .record_heads(statement)
            .expect("a member's statement is kept")
    );
    drop(store);

    let reopened = RoomStore::open_verified(dir.path(), &room.room())
        .expect("the room reopens whatever the order of its feed files");
    assert!(reopened.knows(&pearl_feed.peer()));
    assert_eq!(
        reopened.projected().role_of(&joon_feed.peer()),
        Some(Role::CoOperator)
    );
    joon_feed.peer() < mina_feed.peer()
}

#[test]
fn a_room_reopens_in_both_orders_of_the_files_of_a_successors_co_operator() {
    let orders = [reopen_with(2, 3), reopen_with(3, 2)];
    assert!(
        orders[0] != orders[1],
        "the two runs put the co-operator's file before and after the creator's"
    );
}

#[test]
fn a_withdrawn_co_operator_cannot_start_feeds_at_will() {
    const JUNK: u8 = 20;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let appoint = room.kira.appoint(&[], &mina.peer());
    let withdraw = room.kira.withdraw(&[], &mina.peer());
    let terms = room.terms.clone();

    let mut store = open_store(dir.path(), &room);
    for entry in [&mina_invite, &mina_join, &appoint, &withdraw] {
        store.ingest(entry.clone()).expect("ingests");
    }
    // Mina, having seen the withdrawal, writes an invite and a join for every key she can make,
    // and each of them writes a first entry.
    let mut refused = 0;
    for seed in 0..JUNK {
        let junk = signer(100 + seed);
        let deps = [&appoint, &withdraw];
        let (invite, join) = admit(&terms, &mut mina, &deps, &junk, "Nobody");
        store
            .ingest(invite)
            .expect("an entry of a member is stored");
        store
            .ingest(join.clone())
            .expect("an entry of a member is stored");
        let first = Feed::member(junk, &join).say(&[], "let me in");
        if matches!(store.ingest(first), Err(StoreError::BadChain(_))) {
            refused += 1;
        }
    }
    assert_eq!(
        refused, JUNK,
        "no feed stands on a join the fold finds void"
    );
    assert_eq!(store.feed_count(), 2, "only Kira's and Mina's feeds exist");
    assert_eq!(store.projected().members().len(), 2);

    // The honest case is unharmed: a valid join backs a feed.
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let appoint = room.kira.appoint(&[], &mina.peer());
    let terms = room.terms.clone();
    let pearl = signer(5);
    let (invite, join) = admit(&terms, &mut mina, &[&appoint], &pearl, "Pearl");
    let first = Feed::member(pearl, &join).say(&[], "hello");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path(), &room);
    for entry in [&mina_invite, &mina_join, &appoint, &invite, &join] {
        store.ingest(entry.clone()).expect("ingests");
    }
    assert_eq!(
        store
            .ingest(first)
            .expect("a valid join backs a feed")
            .arrival,
        Arrival::Stored
    );
}

// ── F-13: the founder's own feed takes authority entries only while its membership stands ───

#[test]
fn a_founder_who_is_creator_again_writes_its_steps_on_the_new_feed_only() {
    let mut room = Room3::new();
    let kira_signer = room.kira.signer.clone();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let succession = room.kira.succeed(&[], &mina.peer());
    let terms = room.terms.clone();
    let (invite, join) = admit(&terms, &mut mina, &[&succession], &kira_signer, "Kira");
    let mut kira_again = Feed::member(kira_signer, &join);
    let back = mina.succeed(&[], &kira_again.peer());
    let on_old_feed = room.kira.push(
        &[&back],
        Kind::Terms,
        terms_body("written on the old feed", tokens(100_000)),
    );
    let on_new_feed = kira_again.push(
        &[&back],
        Kind::Terms,
        terms_body("written on the new feed", tokens(100_000)),
    );
    let base = [&mina_invite, &mina_join, &succession, &invite, &join];

    let projection = agreed(&room, &base, &[&back, &on_old_feed, &on_new_feed]);
    assert_eq!(projection.creator(), &kira_again.peer());
    assert_eq!(
        status_of(&projection, &on_old_feed),
        voided(VoidReason::Left, &succession)
    );
    assert_eq!(status_of(&projection, &on_new_feed), valid());
    assert_eq!(projection.terms().0.topic, "written on the new feed");
}

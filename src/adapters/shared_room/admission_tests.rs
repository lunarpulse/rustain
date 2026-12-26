//! Tests of the admission judgment. They drive `judge` and the member hint over rooms written to
//! a real data directory by the real store; nothing here builds a permit by hand.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;

use super::super::authority_tests::{Room3, V3};
use super::super::tests::{Chain, Scene, genesis, invite_body, remove_body, signer};
use super::super::wire::{
    Answer, DeclineReason, Invite, LinkRefusal, ObjectBytes, Pull, RoomOp, RoomRequest,
    Terms as LinkTerms, VoidReason,
};
use super::super::{Kind, RoomHost, RoomStore, VerifiedEntry};
use super::{AdmissionCache, PermitScope, current_members, judge};
use crate::domain::clock::MockClock;
use crate::domain::models::{AppConfig, PeerId};

fn peer(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

/// A host over `data` with rooms on. Its clock and lease are never asked by admission.
fn host_over(data: &Path) -> RoomHost {
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    RoomHost::new(
        data.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    )
}

fn pull() -> RoomOp {
    RoomOp::Pull(Pull {
        feeds: Vec::new(),
        hashes: Vec::new(),
        max_objects: 8,
        max_bytes: 1024,
    })
}

fn request(scene: &Scene, to: &PeerId, op: RoomOp) -> RoomRequest {
    RoomRequest {
        version: 1,
        room: scene.room(),
        to: to.clone(),
        op,
    }
}

/// Kira's room on disk with Mina (seed 2) admitted.
fn room_with_mina(data: &Path) -> (Scene, RoomStore) {
    let mut scene = Scene::new();
    RoomStore::create(data, "session-a", &scene.genesis).expect("room creates");
    let mut store = RoomStore::open_verified(data, &scene.room()).expect("room opens");
    let (invite, join) = scene.admit(&signer(2), "Mina");
    store.ingest(invite).expect("invite stored");
    store.ingest(join).expect("join stored");
    (scene, store)
}

#[test]
fn a_member_operation_needs_the_sender_and_this_host_to_be_current_members() {
    let data = tempfile::tempdir().expect("dir");
    let (scene, _store) = room_with_mina(data.path());
    let (kira, mina) = (peer(1), peer(2));

    let scope = judge(
        &host_over(data.path()),
        &mina,
        &request(&scene, &kira, pull()),
    );
    assert_eq!(scope, Ok(PermitScope::Member));
    // A key that is in no room, and a host that is not in the room, get no standing.
    let stranger = judge(
        &host_over(data.path()),
        &peer(9),
        &request(&scene, &kira, pull()),
    );
    assert_eq!(stranger, Err(LinkRefusal::NotMember));
    let elsewhere = judge(
        &host_over(data.path()),
        &mina,
        &request(&scene, &peer(9), pull()),
    );
    assert_eq!(elsewhere, Err(LinkRefusal::NotMember));
}

#[test]
fn the_next_frame_after_a_removal_is_refused_on_fresh_state() {
    let data = tempfile::tempdir().expect("dir");
    let (mut scene, mut store) = room_with_mina(data.path());
    let (kira, mina) = (peer(1), peer(2));
    let frame = request(&scene, &kira, pull());
    // One host throughout: its open copy of the room must notice the removal on its own.
    let host = host_over(data.path());
    assert_eq!(judge(&host, &mina, &frame), Ok(PermitScope::Member));

    let removal = scene.kira.push(&[], Kind::Remove, remove_body(&mina));
    store.ingest(removal).expect("removal stored");

    assert_eq!(judge(&host, &mina, &frame), Err(LinkRefusal::NotMember));
    // A host that is no longer in the room takes nothing from anyone either.
    let to_removed = request(&scene, &mina, pull());
    assert_eq!(
        judge(&host, &kira, &to_removed),
        Err(LinkRefusal::NotMember)
    );
}

#[test]
fn a_member_of_one_room_has_no_standing_in_another_or_in_one_that_does_not_exist() {
    let data = tempfile::tempdir().expect("dir");
    let (scene, _store) = room_with_mina(data.path());
    let other = genesis(&signer(1), 99);
    RoomStore::create(data.path(), "session-b", &other).expect("second room creates");
    let (kira, mina) = (peer(1), peer(2));

    let mut into_b = request(&scene, &kira, pull());
    into_b.room = other.room_id();
    let mut into_nowhere = request(&scene, &kira, pull());
    into_nowhere.room = genesis(&signer(1), 100).room_id();

    let known = judge(&host_over(data.path()), &mina, &into_b);
    let unknown = judge(&host_over(data.path()), &mina, &into_nowhere);
    assert_eq!(known, Err(LinkRefusal::NotMember));
    // A room that exists and one that does not answer the same: no oracle.
    assert_eq!(known, unknown);
}

#[test]
fn a_frame_for_another_room_version_is_malformed() {
    let data = tempfile::tempdir().expect("dir");
    let (scene, _store) = room_with_mina(data.path());
    let mut frame = request(&scene, &peer(1), pull());
    frame.version = 2;
    assert_eq!(
        judge(&host_over(data.path()), &peer(2), &frame),
        Err(LinkRefusal::Malformed)
    );
    // A sender that is no member is told nothing about the room's version.
    assert_eq!(
        judge(&host_over(data.path()), &peer(9), &frame),
        Err(LinkRefusal::NotMember)
    );
}

fn invite_frame(scene: &Scene, invite: &VerifiedEntry, to: &PeerId) -> RoomRequest {
    request(
        scene,
        to,
        RoomOp::Invite(Box::new(Invite {
            genesis: ObjectBytes::entry(scene.genesis.bytes().to_vec()).expect("genesis"),
            closure: Vec::new(),
            invite: ObjectBytes::entry(invite.bytes().to_vec()).expect("invite"),
            terms: LinkTerms {
                name: scene.terms.name.clone(),
                topic: scene.terms.topic.clone(),
                budget: scene.terms.budget,
            },
            roster: Vec::new(),
        })),
    )
}

#[test]
fn an_invite_is_a_bootstrap_only_for_its_invitee_from_its_signer() {
    let mut scene = Scene::new();
    let invite = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&signer(2), &scene.terms));
    let (kira, mina) = (peer(1), peer(2));
    let empty = tempfile::tempdir().expect("dir");
    let frame = invite_frame(&scene, &invite, &mina);

    assert_eq!(
        judge(&host_over(empty.path()), &kira, &frame),
        Ok(PermitScope::Bootstrap(invite.hash()))
    );
    // Not signed by the sender: another paired peer cannot pass someone else's invite on.
    assert_eq!(
        judge(&host_over(empty.path()), &peer(9), &frame),
        Err(LinkRefusal::NotMember)
    );
    // Not addressed to this host.
    assert_eq!(
        judge(
            &host_over(empty.path()),
            &kira,
            &invite_frame(&scene, &invite, &peer(3))
        ),
        Err(LinkRefusal::NotMember)
    );
}

#[test]
fn a_members_invite_is_taken_by_a_host_whose_copy_still_shows_it_in_the_room() {
    let data = tempfile::tempdir().expect("dir");
    let (mut scene, _store) = room_with_mina(data.path());
    // This host's copy never got its removal, so it still lists Mina as a member. Kira's new
    // invite must still reach her as a card, not be refused until it expires.
    let again = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&signer(2), &scene.terms));
    assert_eq!(
        judge(
            &host_over(data.path()),
            &peer(1),
            &invite_frame(&scene, &again, &peer(2))
        ),
        Ok(PermitScope::Bootstrap(again.hash()))
    );
}

#[test]
fn an_invite_for_a_room_this_host_is_in_tells_a_non_member_nothing() {
    let data = tempfile::tempdir().expect("dir");
    let (scene, _store) = room_with_mina(data.path());
    // A key that is no member of the room signs an invite to this host (Mina) for it.
    let mut outsider = Chain::creator(signer(9), &scene.genesis);
    let invite = outsider.push(&[], Kind::Invite, invite_body(&signer(2), &scene.terms));
    assert_eq!(
        judge(
            &host_over(data.path()),
            &peer(9),
            &invite_frame(&scene, &invite, &peer(2))
        ),
        Err(LinkRefusal::NotMember),
        "the same answer as for a room this host is not in"
    );
}

#[test]
fn an_answer_is_a_bootstrap_only_from_the_invitee_of_an_invite_this_host_sent() {
    let data = tempfile::tempdir().expect("dir");
    let mut scene = Scene::new();
    RoomStore::create(data.path(), "session-a", &scene.genesis).expect("room creates");
    let mut store = RoomStore::open_verified(data.path(), &scene.room()).expect("room opens");
    let invite = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&signer(2), &scene.terms));
    store.ingest(invite.clone()).expect("invite stored");
    let (kira, mina) = (peer(1), peer(2));
    let answer = |hash| RoomOp::Answer {
        invite: hash,
        answer: Answer::Decline(DeclineReason::Declined),
    };

    assert_eq!(
        judge(
            &host_over(data.path()),
            &mina,
            &request(&scene, &kira, answer(invite.hash()))
        ),
        Ok(PermitScope::Bootstrap(invite.hash()))
    );
    // Another paired peer cannot answer for the invitee.
    assert_eq!(
        judge(
            &host_over(data.path()),
            &peer(9),
            &request(&scene, &kira, answer(invite.hash()))
        ),
        Err(LinkRefusal::NotMember)
    );
    // An invite this host never sent.
    let unknown = scene
        .kira
        .build(&[], Kind::Invite, invite_body(&signer(2), &scene.terms));
    assert_eq!(
        judge(
            &host_over(data.path()),
            &mina,
            &request(&scene, &kira, answer(unknown.hash()))
        ),
        Err(LinkRefusal::NotMember)
    );
}

#[test]
fn operations_that_need_a_held_invite_admit_nobody_until_one_is_held() {
    let data = tempfile::tempdir().expect("dir");
    let (scene, _store) = room_with_mina(data.path());
    let void = RoomOp::InviteVoid {
        invite: scene.genesis.hash(),
        reason: VoidReason::Archived,
        changed: Default::default(),
    };
    assert_eq!(
        judge(
            &host_over(data.path()),
            &peer(1),
            &request(&scene, &peer(2), void)
        ),
        Err(LinkRefusal::NotMember)
    );
}

#[test]
fn the_member_hint_lists_current_members_of_every_room_and_none_of_a_removed_one() {
    let data = tempfile::tempdir().expect("dir");
    let (mut scene, mut store) = room_with_mina(data.path());
    let all: HashSet<PeerId> = [peer(1), peer(2)].into();
    let host = host_over(data.path());
    assert_eq!(current_members(&host), all);

    let removal = scene.kira.push(&[], Kind::Remove, remove_body(&peer(2)));
    store.ingest(removal).expect("removal stored");
    assert_eq!(current_members(&host), HashSet::from([peer(1)]));
}

#[test]
fn the_member_hint_never_rebuilds_on_a_question_and_is_rebuilt_at_most_once_a_second() {
    let cache = AdmissionCache::default();
    let builds = Cell::new(0_u32);
    let members: HashSet<PeerId> = [peer(2)].into();
    let rebuild = |now: i64| {
        cache.refresh(now, || {
            builds.set(builds.get() + 1);
            members.clone()
        })
    };

    // Not built: nobody is known, and asking walks nothing however often.
    for _ in 0..1_000 {
        assert!(!cache.knows(&peer(2)));
    }
    assert_eq!(builds.get(), 0);
    assert!(cache.stale(10_000));
    assert!(rebuild(10_000));
    assert!(cache.knows(&peer(2)) && !cache.knows(&peer(9)));
    // Inside the interval it is not due, and a flood of refresh calls rebuilds nothing.
    for at in 10_000..10_900 {
        assert!(!cache.stale(at));
        assert!(!rebuild(at));
    }
    assert_eq!(builds.get(), 1);
    // After the interval it is due once.
    assert!(cache.stale(11_000));
    assert!(rebuild(11_000));
    assert!(!rebuild(11_001));
    assert_eq!(builds.get(), 2);
    // A local change of membership makes it due at once; the old peers stay until replaced.
    cache.invalidate();
    assert!(cache.knows(&peer(2)));
    assert!(cache.stale(11_002));
    assert!(rebuild(11_002));
    assert_eq!(builds.get(), 3);
}

#[test]
fn a_change_that_lands_during_a_rebuild_leaves_the_hint_due() {
    let cache = AdmissionCache::default();
    assert!(cache.refresh(10_000, || {
        cache.invalidate();
        HashSet::new()
    }));
    assert!(
        cache.stale(10_001),
        "the rebuild read state older than the change"
    );
}

#[test]
fn a_host_answers_from_the_hint_and_rebuilds_it_only_when_asked_to() {
    use super::RoomAuthority as _;
    let data = tempfile::tempdir().expect("dir");
    let (_scene, _store) = room_with_mina(data.path());
    let host = host_over(data.path());
    assert!(
        !host.may_open(&peer(2)),
        "not built yet: refused, nothing read"
    );
    assert!(host.members_stale());
    host.refresh_members();
    assert!(host.may_open(&peer(2)));
    assert!(!host.may_open(&peer(9)));
}

// ── a push to a host the room removed (28.8, F-10) ──────────────────────────────────────────

fn push(
    room: &super::super::RoomId,
    version: u16,
    to: &PeerId,
    entry: &VerifiedEntry,
) -> RoomRequest {
    RoomRequest {
        version,
        room: *room,
        to: to.clone(),
        op: RoomOp::Push {
            entries: vec![ObjectBytes::entry(entry.bytes().to_vec()).expect("an entry fits")],
        },
    }
}

/// Only a room with co-operators takes a push at a host it removed, and only a removed one:
/// that is how a removal a withdrawal voided reaches the member it gives back. A room without
/// co-operators, and a host that merely left, are told nothing, as before.
#[test]
fn a_push_to_a_removed_host_is_taken_only_in_a_room_with_co_operators() {
    // Version 1: Kira removed Mina; a push from Kira to Mina's host is refused.
    let data = tempfile::tempdir().expect("dir");
    let (mut scene, mut store) = room_with_mina(data.path());
    let removal = scene.kira.push(&[], Kind::Remove, remove_body(&peer(2)));
    store.ingest(removal.clone()).expect("removal stored");
    let frame = push(&scene.room(), 1, &peer(2), &removal);
    assert_eq!(
        judge(&host_over(data.path()), &peer(1), &frame),
        Err(LinkRefusal::NotMember)
    );

    // Version 3: the same removal, and one member that left on its own.
    let data = tempfile::tempdir().expect("dir");
    let mut room = Room3::new();
    RoomStore::create(data.path(), "session-a", &room.genesis).expect("room creates");
    let mut store = RoomStore::open_verified(data.path(), &room.room()).expect("room opens");
    let (_, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (mut joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    let removal = room.kira.remove(&[], &peer(2));
    let leave = joon.leave(&[]);
    for entry in [
        &mina_invite,
        &mina_join,
        &joon_invite,
        &joon_join,
        &removal,
        &leave,
    ] {
        store.ingest(entry.clone()).expect("stored");
    }
    let host = host_over(data.path());
    assert_eq!(
        judge(&host, &peer(1), &push(&room.room(), V3, &peer(2), &removal)),
        Ok(PermitScope::Member)
    );
    assert_eq!(
        judge(&host, &peer(1), &push(&room.room(), V3, &peer(3), &leave)),
        Err(LinkRefusal::NotMember)
    );
    // A pull is never served to a removed host.
    let pull_frame = RoomRequest {
        version: V3,
        room: room.room(),
        to: peer(2),
        op: pull(),
    };
    assert_eq!(
        judge(&host, &peer(1), &pull_frame),
        Err(LinkRefusal::NotMember)
    );
}

//! Tests of the authority fold of profile 3 (Story 28.8, A3b): co-operators, succession, archive
//! and the three causal cases of AD-2802 for each invalidator. They drive `fold` over entries
//! signed by `sign_entry`; nothing here builds a projection by hand. Every scenario that has
//! concurrent entries folds all their arrival orders and requires one projection.

use super::authority_tests::{Feed, Room3, V3, admit, coop_body, status_of};
use super::fold::{Phase, Role, Void};
use super::profile::Profile;
use super::tests::{permutations, set_of, signer, terms_body, tokens};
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

fn void_without_cause(reason: VoidReason) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void { reason, by: None }))
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

/// A room of Kira (creator) and Mina, admitted.
struct Pair {
    room: Room3,
    mina: Feed,
    mina_invite: VerifiedEntry,
    mina_join: VerifiedEntry,
}

fn pair() -> Pair {
    let mut room = Room3::new();
    let (mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    Pair {
        room,
        mina,
        mina_invite,
        mina_join,
    }
}

#[test]
fn the_creator_appoints_and_withdraws_a_co_operator() {
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let withdraw = p.room.kira.withdraw(&[], &mina);
    let base = [&p.mina_invite, &p.mina_join];

    let appointed = project(&set_of(&p.room.genesis, &[base[0], base[1], &appoint]));
    assert_eq!(appointed.role_of(&mina), Some(Role::CoOperator));
    assert_eq!(appointed.role_of(&p.room.kira.peer()), Some(Role::Creator));
    assert!(appointed.may_invite_or_remove(&mina));
    assert_eq!(appointed.role_changes().len(), 1);
    let change = &appointed.role_changes()[0];
    assert_eq!(
        (change.entry, &change.by, &change.member, change.appointed),
        (appoint.hash(), &p.room.kira.peer(), &mina, true)
    );

    let back = project(&set_of(
        &p.room.genesis,
        &[base[0], base[1], &appoint, &withdraw],
    ));
    assert_eq!(back.role_of(&mina), Some(Role::Member));
    assert!(!back.may_invite_or_remove(&mina));
    assert_eq!(back.role_changes().len(), 2);
    assert!(!back.role_changes()[1].appointed);
    assert_eq!(status_of(&back, &withdraw), valid());
}

#[test]
fn a_member_who_is_not_the_creator_cannot_appoint_and_the_target_must_be_a_member() {
    let mut p = pair();
    let mina = p.mina.peer();
    let stranger = signer(9).identity().peer_id.clone();
    let appoint = p.room.kira.appoint(&[], &mina);
    // Mina is a co-operator and still may not appoint.
    let by_mina = p
        .mina
        .push(&[&appoint], Kind::CoopAppoint, coop_body(&stranger));
    let of_stranger = p.room.kira.appoint(&[], &stranger);
    let twice = p.room.kira.appoint(&[], &mina);
    let projection = project(&set_of(
        &p.room.genesis,
        &[
            &p.mina_invite,
            &p.mina_join,
            &appoint,
            &by_mina,
            &of_stranger,
            &twice,
        ],
    ));
    assert_eq!(
        status_of(&projection, &by_mina),
        void_without_cause(VoidReason::NotAuthority)
    );
    assert_eq!(
        status_of(&projection, &of_stranger),
        void_without_cause(VoidReason::NotAMember)
    );
    assert_eq!(
        status_of(&projection, &twice),
        void_without_cause(VoidReason::AlreadyMember)
    );
    assert_eq!(projection.role_changes().len(), 1);
}

#[test]
fn a_co_operator_invites_and_the_join_needs_no_creator_entry() {
    let mut p = pair();
    let appoint = p.room.kira.appoint(&[], &p.mina.peer());
    let pearl = signer(5);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.mina, &[&appoint], &pearl, "Pearl");
    let projection = project(&set_of(
        &p.room.genesis,
        &[&p.mina_invite, &p.mina_join, &appoint, &invite, &join],
    ));
    assert_eq!(status_of(&projection, &invite), valid());
    assert_eq!(status_of(&projection, &join), valid());
    let member = projection
        .current_member(&pearl.identity().peer_id)
        .expect("Pearl joined");
    assert_eq!(member.invited_by.as_ref(), Some(&p.mina.peer()));
    assert_eq!(
        projection.role_of(&pearl.identity().peer_id),
        Some(Role::Member)
    );
}

#[test]
fn a_join_is_the_inviters_own_entry() {
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let pearl = signer(5);
    let terms = p.room.terms.clone();
    // Mina invites; Kira appends the join of Mina's invite.
    let invite = p.mina.push(
        &[&appoint],
        Kind::Invite,
        super::tests::invite_body(&pearl, &terms),
    );
    let accepted = super::object::sign_acceptance(
        &pearl,
        V3,
        super::object::UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: super::authority_tests::descriptor3("Pearl"),
        },
    )
    .expect("acceptance signs");
    let join = p
        .room
        .kira
        .push(&[&invite], Kind::Join, super::tests::join_body(&accepted));
    let projection = project(&set_of(
        &p.room.genesis,
        &[&p.mina_invite, &p.mina_join, &appoint, &invite, &join],
    ));
    assert_eq!(
        status_of(&projection, &join),
        void_without_cause(VoidReason::NotAuthority)
    );
    assert!(
        projection
            .current_member(&pearl.identity().peer_id)
            .is_none()
    );
}

#[test]
fn an_invite_of_a_withdrawn_co_operator_joins_by_the_three_causal_cases() {
    let pearl = signer(5);

    // The join precedes the withdrawal: the creator saw it, so it stays valid.
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.mina, &[&appoint], &pearl, "Pearl");
    let withdraw = p.room.kira.withdraw(&[&join], &mina);
    let seen = agreed(
        &p.room,
        &[&p.mina_invite, &p.mina_join, &appoint],
        &[&invite, &join, &withdraw],
    );
    assert_eq!(status_of(&seen, &join), valid());
    assert!(seen.current_member(&pearl.identity().peer_id).is_some());

    // The join is concurrent with the withdrawal: void, in every arrival order.
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.mina, &[&appoint], &pearl, "Pearl");
    let withdraw = p.room.kira.withdraw(&[], &mina);
    let concurrent = agreed(
        &p.room,
        &[&p.mina_invite, &p.mina_join, &appoint],
        &[&invite, &join, &withdraw],
    );
    assert_eq!(
        status_of(&concurrent, &join),
        voided(VoidReason::CoopWithdrawn, &withdraw)
    );
    assert_eq!(
        status_of(&concurrent, &invite),
        voided(VoidReason::CoopWithdrawn, &withdraw)
    );
    assert!(
        concurrent
            .current_member(&pearl.identity().peer_id)
            .is_none()
    );
    assert_eq!(concurrent.role_of(&mina), Some(Role::Member));

    // The withdrawal precedes the invite: Mina wrote it knowing, so it never held authority.
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let withdraw = p.room.kira.withdraw(&[], &mina);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.mina, &[&appoint, &withdraw], &pearl, "Pearl");
    let after = agreed(
        &p.room,
        &[&p.mina_invite, &p.mina_join, &appoint, &withdraw],
        &[&invite, &join],
    );
    assert_eq!(
        status_of(&after, &invite),
        void_without_cause(VoidReason::NotAuthority)
    );
    assert_eq!(
        status_of(&after, &join),
        void_without_cause(VoidReason::NotAuthority)
    );
    assert!(after.current_member(&pearl.identity().peer_id).is_none());
}

#[test]
fn a_co_operator_removes_a_member_and_earlier_history_stays() {
    let mut p = pair();
    let mina = p.mina.peer();
    let (mut joon, joon_invite, joon_join) = p.room.admit(&signer(3), "Joon");
    let appoint = p.room.kira.appoint(&[], &mina);
    let before = joon.say(&[], "before the removal");
    let removal = p.mina.remove(&[&appoint, &before], &joon.peer());
    let after = joon.say(&[], "after the removal");
    let projection = agreed(
        &p.room,
        &[
            &p.mina_invite,
            &p.mina_join,
            &joon_invite,
            &joon_join,
            &appoint,
            &before,
        ],
        &[&removal, &after],
    );
    assert_eq!(status_of(&projection, &removal), valid());
    assert_eq!(status_of(&projection, &before), valid());
    assert_eq!(
        status_of(&projection, &after),
        voided(VoidReason::Removed, &removal)
    );
    let joon_member = projection
        .members()
        .iter()
        .find(|member| member.peer == joon.peer())
        .expect("Joon had a membership");
    assert_eq!(
        joon_member.state,
        MemberState::Removed {
            entry: removal.hash()
        }
    );
    assert!(!joon_member.holds_place);
}

#[test]
fn nobody_removes_the_creator() {
    let mut p = pair();
    let appoint = p.room.kira.appoint(&[], &p.mina.peer());
    let removal = p.mina.remove(&[&appoint], &p.room.kira.peer());
    let projection = project(&set_of(
        &p.room.genesis,
        &[&p.mina_invite, &p.mina_join, &appoint, &removal],
    ));
    assert_eq!(
        status_of(&projection, &removal),
        void_without_cause(VoidReason::CreatorTarget)
    );
    assert_eq!(projection.creator(), &p.room.kira.peer());
    assert_eq!(projection.role_of(&p.room.kira.peer()), Some(Role::Creator));
}

#[test]
fn a_removal_concurrent_with_its_authors_withdrawal_is_void_and_the_member_is_back() {
    let mut p = pair();
    let mina = p.mina.peer();
    let (mut joon, joon_invite, joon_join) = p.room.admit(&signer(3), "Joon");
    let (mut bo, bo_invite, bo_join) = p.room.admit(&signer(4), "Bo");
    let appoint = p.room.kira.appoint(&[], &mina);
    let seen_by_mina = joon.say(&[], "first");
    let bo_post = bo.say(&[], "from Bo");
    // Mina removed Bo first, and the creator saw that before it withdrew her role. Then Mina
    // removes Joon while the creator withdraws, neither knowing of the other.
    let earlier = p.mina.remove(&[&appoint, &bo_post], &bo.peer());
    let removal = p.mina.remove(&[&seen_by_mina], &joon.peer());
    let withdraw = p.room.kira.withdraw(&[&earlier], &mina);
    let base = [
        &p.mina_invite,
        &p.mina_join,
        &joon_invite,
        &joon_join,
        &bo_invite,
        &bo_join,
        &appoint,
        &seen_by_mina,
        &bo_post,
    ];
    let projection = agreed(&p.room, &base, &[&earlier, &removal, &withdraw]);

    assert_eq!(
        status_of(&projection, &removal),
        voided(VoidReason::CoopWithdrawn, &withdraw)
    );
    assert_eq!(status_of(&projection, &earlier), valid());
    let state_of = |peer: &PeerId| {
        projection
            .members()
            .iter()
            .find(|member| member.peer == *peer)
            .expect("member")
            .state
    };
    assert_eq!(state_of(&joon.peer()), MemberState::Current);
    assert_eq!(
        state_of(&bo.peer()),
        MemberState::Removed {
            entry: earlier.hash()
        }
    );
    assert_eq!(projection.restorations().len(), 1);
    let restored = &projection.restorations()[0];
    assert_eq!(
        (
            &restored.member,
            restored.removal,
            &restored.removed_by,
            restored.withdrawal
        ),
        (&joon.peer(), removal.hash(), &mina, withdraw.hash())
    );
}

#[test]
fn a_member_who_is_removed_and_joins_again_is_no_co_operator() {
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let removal = p.room.kira.remove(&[], &mina);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.room.kira, &[], &signer(2), "Mina");
    let projection = project(&set_of(
        &p.room.genesis,
        &[
            &p.mina_invite,
            &p.mina_join,
            &appoint,
            &removal,
            &invite,
            &join,
        ],
    ));
    assert_eq!(status_of(&projection, &join), valid());
    assert_eq!(projection.role_of(&mina), Some(Role::Member));
    assert!(!projection.may_invite_or_remove(&mina));
}

#[test]
fn a_join_concurrent_with_a_terms_change_is_void() {
    let mut p = pair();
    let mina = p.mina.peer();
    let appoint = p.room.kira.appoint(&[], &mina);
    let pearl = signer(5);
    let terms = p.room.terms.clone();
    let (invite, join) = admit(&terms, &mut p.mina, &[&appoint], &pearl, "Pearl");
    let change = p.room.change_terms("a new topic");
    let projection = agreed(
        &p.room,
        &[&p.mina_invite, &p.mina_join, &appoint],
        &[&invite, &join, &change],
    );
    let Some(EntryStatus::Void(found)) = status_of(&projection, &join) else {
        panic!("the join concurrent with the terms change is void");
    };
    assert!(matches!(found.reason, VoidReason::TermsChanged(c) if c.topic && !c.budget));
    assert_eq!(found.by, Some(change.hash()));
    assert!(
        projection
            .current_member(&pearl.identity().peer_id)
            .is_none()
    );
}

#[test]
fn a_succession_hands_the_creator_role_to_a_current_member_and_ends_the_founders() {
    let mut p = pair();
    let mina = p.mina.peer();
    let succession = p.room.kira.succeed(&[], &mina);
    let late_terms = p.room.change_terms("after the hand-over");
    let late_post = p.room.kira.say(&[], "still here");
    let new_terms = p.mina.push(
        &[&succession],
        Kind::Terms,
        terms_body("the successor's topic", tokens(100_000)),
    );
    let base = [&p.mina_invite, &p.mina_join];
    let projection = agreed(
        &p.room,
        &base,
        &[&succession, &late_terms, &late_post, &new_terms],
    );

    assert_eq!(projection.creator(), &mina);
    assert_eq!(projection.role_of(&mina), Some(Role::Creator));
    assert_eq!(projection.role_of(&p.room.kira.peer()), None);
    assert!(!projection.creator_feed_open());
    assert_eq!(
        projection.members()[0].state,
        MemberState::Left {
            entry: succession.hash()
        }
    );
    assert_eq!(status_of(&projection, &succession), valid());
    assert_eq!(
        status_of(&projection, &late_terms),
        voided(VoidReason::Succeeded, &succession)
    );
    assert_eq!(
        status_of(&projection, &late_post),
        voided(VoidReason::Left, &succession)
    );
    assert_eq!(status_of(&projection, &new_terms), valid());
    assert_eq!(projection.terms().0.topic, "the successor's topic");
}

#[test]
fn a_successor_who_has_not_seen_the_succession_holds_no_authority_yet() {
    let mut p = pair();
    let succession = p.room.kira.succeed(&[], &p.mina.peer());
    let unaware = p.mina.push(
        &[],
        Kind::Terms,
        terms_body("written before knowing", tokens(100_000)),
    );
    let projection = agreed(
        &p.room,
        &[&p.mina_invite, &p.mina_join],
        &[&succession, &unaware],
    );
    assert_eq!(
        status_of(&projection, &unaware),
        void_without_cause(VoidReason::NotAuthority)
    );
    assert_eq!(projection.creator(), &p.mina.peer());
}

#[test]
fn a_succession_must_name_a_current_member_other_than_the_creator() {
    let mut p = pair();
    let stranger = signer(9).identity().peer_id.clone();
    let to_stranger = p.room.kira.succeed(&[], &stranger);
    let to_self = p.room.kira.succeed(&[], &p.room.kira.peer());
    let removal = p.room.kira.remove(&[], &p.mina.peer());
    let to_removed = p.room.kira.succeed(&[], &p.mina.peer());
    let projection = project(&set_of(
        &p.room.genesis,
        &[
            &p.mina_invite,
            &p.mina_join,
            &to_stranger,
            &to_self,
            &removal,
            &to_removed,
        ],
    ));
    for entry in [&to_stranger, &to_self, &to_removed] {
        assert_eq!(
            status_of(&projection, entry),
            void_without_cause(VoidReason::NotSuccessor)
        );
    }
    assert_eq!(projection.creator(), &p.room.kira.peer());
    assert!(projection.creator_feed_open());
}

#[test]
fn an_archive_ends_the_activity_of_the_room_and_keeps_the_leave() {
    let mut p = pair();
    let (mut joon, joon_invite, joon_join) = p.room.admit(&signer(3), "Joon");
    let appoint = p.room.kira.appoint(&[], &p.mina.peer());
    let before = joon.say(&[], "before the archive");
    let archive = p.room.kira.archive(&[&before]);
    let concurrent_post = joon.say(&[], "written without knowing");
    let concurrent_leave = joon.leave(&[]);
    let late_invite = p.mina.push(
        &[&appoint, &archive],
        Kind::Invite,
        super::tests::invite_body(&signer(5), &p.room.terms),
    );
    let base = [
        &p.mina_invite,
        &p.mina_join,
        &joon_invite,
        &joon_join,
        &appoint,
        &before,
    ];
    let projection = agreed(
        &p.room,
        &base,
        &[&archive, &concurrent_post, &concurrent_leave, &late_invite],
    );
    assert_eq!(
        projection.phase(),
        Phase::Archived {
            entry: archive.hash()
        }
    );
    assert_eq!(status_of(&projection, &archive), valid());
    assert_eq!(status_of(&projection, &before), valid());
    assert_eq!(
        status_of(&projection, &concurrent_post),
        voided(VoidReason::Archived, &archive)
    );
    assert_eq!(
        status_of(&projection, &late_invite),
        voided(VoidReason::Archived, &archive)
    );
    // A member may still drop its copy.
    assert_eq!(status_of(&projection, &concurrent_leave), valid());
    assert!(!projection.acts(&p.mina.peer()));
    assert!(!projection.may_invite_or_remove(&p.room.kira.peer()));
}

#[test]
fn the_room_ends_when_no_member_holds_a_place() {
    let mut p = pair();
    let before_archive = p.room.kira.leave(&[]);
    let archive = p.room.kira.archive(&[]);
    let kira_leaves = p.room.kira.leave(&[]);
    let mina_leaves = p.mina.leave(&[&archive]);
    let base = [&p.mina_invite, &p.mina_join];

    let archived = project(&set_of(
        &p.room.genesis,
        &[base[0], base[1], &before_archive, &archive],
    ));
    assert_eq!(
        status_of(&archived, &before_archive),
        void_without_cause(VoidReason::CreatorLeave)
    );
    assert!(matches!(archived.phase(), Phase::Archived { .. }));

    let ended = agreed(
        &p.room,
        &[base[0], base[1], &before_archive, &archive],
        &[&kira_leaves, &mina_leaves],
    );
    assert_eq!(status_of(&ended, &kira_leaves), valid());
    assert_eq!(ended.phase(), Phase::Ended);
    assert!(!ended.acts(&p.room.kira.peer()));
}

#[test]
fn all_arrival_orders_of_a_busy_room_give_one_projection() {
    let mut p = pair();
    let mina = p.mina.peer();
    let (mut joon, joon_invite, joon_join) = p.room.admit(&signer(3), "Joon");
    let appoint = p.room.kira.appoint(&[], &mina);
    let post = joon.say(&[], "hello");
    let removal = p.mina.remove(&[&appoint, &post], &joon.peer());
    let withdraw = p.room.kira.withdraw(&[], &mina);
    let change = p.room.change_terms("a new topic");
    let archive = p.room.kira.archive(&[]);
    let base = [
        &p.mina_invite,
        &p.mina_join,
        &joon_invite,
        &joon_join,
        &appoint,
        &post,
    ];
    let projection = agreed(&p.room, &base, &[&removal, &withdraw, &change, &archive]);
    assert_eq!(
        status_of(&projection, &removal),
        voided(VoidReason::CoopWithdrawn, &withdraw)
    );
    assert!(matches!(projection.phase(), Phase::Archived { .. }));
}

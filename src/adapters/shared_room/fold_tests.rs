//! Tests of the fold and of the record layer. They drive `fold`, `record_outcome`, `sign_heads`
//! and `verify_heads` over entries signed by `sign_entry`; nothing here builds a projection by
//! hand.

use serde_json::json;

use super::evidence::{HeadRef, RecordOutcome, record_outcome, sign_heads, verify_heads};
use super::fold::{
    EntryStatus, InviteState, MemberState, Projection, TermsChange, VerifiedSet, Void, VoidReason,
    fold,
};
use super::object::{EntryHash, ObjectError, RefusalReason, VerifiedEntry};
use super::profile::{Kind, MAX_MEMBERS, Profile};
use super::tests::{
    Chain, Scene, acceptance, invite_body, join_body, permutations, refused_body, remove_body,
    set_of, signer, terms_body, tokens,
};

fn project(set: &VerifiedSet) -> Projection {
    fold(set, Profile::for_genesis(1).expect("version 1"))
}

/// Fold `base` plus `entries` inserted in every order; all orders must agree.
fn agreed(base: &VerifiedSet, entries: &[&VerifiedEntry]) -> Projection {
    let mut first: Option<Projection> = None;
    for order in permutations(entries) {
        let mut set = base.clone();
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

fn budget_change() -> TermsChange {
    TermsChange {
        topic: false,
        budget: true,
    }
}

#[test]
fn a_new_room_holds_its_creator_alone_on_the_genesis_terms() {
    let scene = Scene::new();
    let projection = project(&set_of(&scene.genesis, &[]));
    assert_eq!(projection.members().len(), 1);
    let creator = &projection.members()[0];
    assert_eq!(creator.peer, scene.kira.peer());
    assert_eq!(creator.state, MemberState::Current);
    assert_eq!(creator.joined, None);
    assert_eq!(creator.membership, *scene.room().as_hash());
    let (terms, entry) = projection.terms();
    assert_eq!(*terms, scene.terms);
    assert_eq!(*entry, scene.genesis.hash());
    assert!(projection.posts().is_empty() && projection.invites().is_empty());
    assert_eq!(projection.status(&scene.genesis.hash()), valid());
}

#[test]
fn a_join_wraps_one_invite_and_makes_one_member_with_its_inviter() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let projection = project(&set_of(&scene.genesis, &[&invite, &join]));

    assert_eq!(projection.members().len(), 2);
    let member = &projection.members()[1];
    assert_eq!(member.peer, mina.identity().peer_id);
    assert_eq!(member.state, MemberState::Current);
    assert_eq!(member.joined, Some(join.hash()));
    assert_eq!(member.membership, *join.hash().as_hash());
    assert_eq!(member.invited_by, Some(scene.kira.peer()));
    assert_eq!(member.invite, Some(invite.hash()));
    assert_eq!(member.descriptor.operator_label, "Mina");
    assert_eq!(
        projection.invites()[0].state,
        InviteState::Joined { join: join.hash() }
    );
    assert!(
        projection
            .current_member(&mina.identity().peer_id)
            .is_some()
    );
}

#[test]
fn removal_before_and_after_a_post_keeps_the_history_that_preceded_it() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let before = chain.say(&[], "before");
    let concurrent = chain.say(&[], "concurrent");
    // The creator removes Mina having seen only her first post.
    let removal = scene
        .kira
        .push(&[&before], Kind::Remove, remove_body(&chain.peer()));
    let after = chain.say(&[&removal], "after");
    let base = set_of(&scene.genesis, &[&invite, &join]);
    let projection = agreed(&base, &[&before, &concurrent, &removal, &after]);

    assert_eq!(projection.status(&removal.hash()), valid());
    assert_eq!(projection.status(&before.hash()), valid());
    assert_eq!(
        projection.status(&concurrent.hash()),
        voided(VoidReason::Removed, &removal)
    );
    assert_eq!(
        projection.status(&after.hash()),
        voided(VoidReason::Removed, &removal)
    );
    assert_eq!(
        projection.members()[1].state,
        MemberState::Removed {
            entry: removal.hash()
        }
    );
    // The post that preceded the removal stays, under the former member.
    let posts = projection.posts();
    assert_eq!(posts.len(), 3);
    let kept = posts
        .iter()
        .find(|post| post.entry == before.hash())
        .expect("the earlier post is listed");
    assert_eq!(kept.text, "before");
    assert_eq!(kept.author, chain.peer());
    let author = projection.author_of(kept).expect("a membership");
    assert_eq!(author.descriptor.operator_label, "Mina");
    assert!(matches!(author.state, MemberState::Removed { .. }));
    assert!(projection.current_member(&chain.peer()).is_none());
}

#[test]
fn a_removal_that_has_seen_every_post_voids_none_of_them() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let first = chain.say(&[], "one");
    let second = chain.say(&[], "two");
    let removal = scene
        .kira
        .push(&[&second], Kind::Remove, remove_body(&chain.peer()));
    let base = set_of(&scene.genesis, &[&invite, &join]);
    let projection = agreed(&base, &[&first, &second, &removal]);
    assert_eq!(projection.status(&first.hash()), valid());
    assert_eq!(projection.status(&second.hash()), valid());
    assert!(
        projection
            .posts()
            .iter()
            .all(|post| post.status == EntryStatus::Valid)
    );
}

#[test]
fn a_leave_ends_the_membership_and_voids_what_follows_it() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let kept = chain.say(&[], "kept");
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let late = chain.say(&[], "late");
    let base = set_of(&scene.genesis, &[&invite, &join]);
    let projection = agreed(&base, &[&kept, &leave, &late]);
    assert_eq!(projection.status(&kept.hash()), valid());
    assert_eq!(projection.status(&leave.hash()), valid());
    assert_eq!(
        projection.status(&late.hash()),
        voided(VoidReason::Left, &leave)
    );
    assert_eq!(
        projection.members()[1].state,
        MemberState::Left {
            entry: leave.hash()
        }
    );
}

#[test]
fn a_leave_concurrent_with_a_removal_is_void_and_the_removal_stands() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&chain.peer()));
    let base = set_of(&scene.genesis, &[&invite, &join]);
    let projection = agreed(&base, &[&leave, &removal]);
    assert_eq!(projection.status(&removal.hash()), valid());
    assert_eq!(
        projection.status(&leave.hash()),
        voided(VoidReason::Removed, &removal)
    );
    assert!(matches!(
        projection.members()[1].state,
        MemberState::Removed { .. }
    ));
}

#[test]
fn removing_a_member_who_already_left_has_no_effect() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let removal = scene
        .kira
        .push(&[&leave], Kind::Remove, remove_body(&chain.peer()));
    let projection = project(&set_of(&scene.genesis, &[&invite, &join, &leave, &removal]));
    assert_eq!(
        projection.status(&removal.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::NotAMember,
            by: None
        }))
    );
    assert!(matches!(
        projection.members()[1].state,
        MemberState::Left { .. }
    ));
}

#[test]
fn a_creator_target_removal_and_a_creator_leave_have_no_effect() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let kira_peer = scene.kira.peer();
    let removal = scene.kira.push(&[], Kind::Remove, remove_body(&kira_peer));
    let leave = scene.kira.push(&[], Kind::Leave, json!({}));
    let later = scene.kira.say(&[], "still here");
    let projection = project(&set_of(
        &scene.genesis,
        &[&invite, &join, &removal, &leave, &later],
    ));
    assert_eq!(
        projection.status(&removal.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::CreatorTarget,
            by: None
        }))
    );
    assert_eq!(
        projection.status(&leave.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::CreatorLeave,
            by: None
        }))
    );
    assert_eq!(projection.status(&later.hash()), valid());
    assert_eq!(projection.members()[0].state, MemberState::Current);
    assert!(projection.current_member(&kira_peer).is_some());
    assert_eq!(projection.members().len(), 2);
}

#[test]
fn a_non_creators_invite_removal_terms_and_join_are_void() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let joon = signer(3);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let joon_invite = chain.push(&[], Kind::Invite, invite_body(&joon, &scene.terms));
    let terms = chain.push(&[], Kind::Terms, terms_body("hijack", tokens(1)));
    let remove = chain.push(&[], Kind::Remove, remove_body(&scene.kira.peer()));
    let accepted = acceptance(&joon, &joon_invite, scene.terms.digest(), "Joon");
    let fake_join = chain.push(&[], Kind::Join, join_body(&accepted));
    // Kira cannot be tricked into the same by referencing it: her join names no valid invite.
    let creator_join = scene.kira.push(&[], Kind::Join, join_body(&accepted));
    let projection = project(&set_of(
        &scene.genesis,
        &[
            &invite,
            &join,
            &joon_invite,
            &terms,
            &remove,
            &fake_join,
            &creator_join,
        ],
    ));
    for entry in [&joon_invite, &terms, &remove, &fake_join] {
        assert_eq!(
            projection.status(&entry.hash()),
            Some(EntryStatus::Void(Void {
                reason: VoidReason::NotAuthority,
                by: None
            }))
        );
    }
    assert_eq!(
        projection.status(&creator_join.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::UnknownInvite,
            by: None
        }))
    );
    assert_eq!(*projection.terms().0, scene.terms);
    assert_eq!(projection.members().len(), 2);
    assert!(projection.current_member(&scene.kira.peer()).is_some());
    let listed = projection
        .invites()
        .iter()
        .find(|listed| listed.entry == joon_invite.hash())
        .expect("the void invite is listed");
    assert!(matches!(listed.state, InviteState::Void(_)));
}

#[test]
fn a_rejoin_is_a_separate_membership() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, first_join) = scene.admit(&mina, "Mina");
    let mut old = Chain::member(signer(2), &first_join);
    let old_post = old.say(&[], "first stay");
    let removal = scene
        .kira
        .push(&[&old_post], Kind::Remove, remove_body(&old.peer()));
    let (second_invite, second_join) = scene.admit(&mina, "Mina");
    let mut fresh = Chain::member(signer(2), &second_join);
    let new_post = fresh.say(&[&removal], "second stay");
    let stale = old.say(&[&removal], "in the old feed");
    let projection = project(&set_of(
        &scene.genesis,
        &[
            &invite,
            &first_join,
            &old_post,
            &removal,
            &second_invite,
            &second_join,
            &new_post,
            &stale,
        ],
    ));

    let members = projection.members();
    assert_eq!(members.len(), 3);
    assert_eq!(members[1].peer, members[2].peer);
    assert_ne!(members[1].membership, members[2].membership);
    assert!(matches!(members[1].state, MemberState::Removed { .. }));
    assert_eq!(members[2].state, MemberState::Current);
    assert_eq!(
        projection.current_member(&old.peer()).map(|m| m.joined),
        Some(Some(second_join.hash()))
    );
    assert_eq!(projection.status(&old_post.hash()), valid());
    assert_eq!(projection.status(&new_post.hash()), valid());
    assert_eq!(
        projection.status(&stale.hash()),
        voided(VoidReason::Removed, &removal)
    );
    let new = projection
        .posts()
        .iter()
        .find(|post| post.entry == new_post.hash())
        .expect("listed");
    assert_eq!(new.member, Some(2));
}

#[test]
fn an_invite_for_a_current_member_is_void() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let again = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    let projection = project(&set_of(&scene.genesis, &[&invite, &join, &again]));
    assert_eq!(
        projection.status(&again.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::AlreadyMember,
            by: None
        }))
    );
}

#[test]
fn a_second_join_for_one_invite_is_void() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let accepted = acceptance(&mina, &invite, scene.terms.digest(), "Mina");
    let twice = scene.kira.push(&[], Kind::Join, join_body(&accepted));
    let projection = project(&set_of(&scene.genesis, &[&invite, &join, &twice]));
    assert_eq!(
        projection.status(&twice.hash()),
        voided(VoidReason::InviteUsed, &join)
    );
    assert_eq!(projection.members().len(), 2);
}

#[test]
fn an_acceptance_by_another_key_is_not_the_invitees() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let thief = signer(9);
    let invite = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    let forged = acceptance(&thief, &invite, scene.terms.digest(), "Thief");
    let join = scene.kira.push(&[], Kind::Join, join_body(&forged));
    let projection = project(&set_of(&scene.genesis, &[&invite, &join]));
    assert_eq!(
        projection.status(&join.hash()),
        voided(VoidReason::AcceptanceMismatch, &invite)
    );
    assert_eq!(projection.members().len(), 1);
}

#[test]
fn terms_concurrent_with_an_acceptance_void_that_join_in_every_arrival_order() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let invite = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    // Mina signs on the terms she saw; Kira changes the budget before the join is appended.
    let old_digest = scene.terms.digest();
    let change = scene.change_terms("ship the docs", tokens(50_000));
    let accepted = acceptance(&mina, &invite, old_digest, "Mina");
    let join = scene.kira.push(&[], Kind::Join, join_body(&accepted));
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let base = set_of(&scene.genesis, &[]);
    let projection = agreed(&base, &[&invite, &change, &join, &post]);

    assert_eq!(
        projection.status(&join.hash()),
        voided(VoidReason::TermsChanged(budget_change()), &change)
    );
    assert_eq!(projection.members().len(), 1);
    assert_eq!(
        projection.status(&post.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::NoMembership,
            by: Some(EntryHash::from_hash(*join.hash().as_hash()))
        }))
    );
    assert_eq!(
        projection.invites()[0].state,
        InviteState::Void(Void {
            reason: VoidReason::TermsChanged(budget_change()),
            by: Some(change.hash())
        })
    );
    assert_eq!(projection.terms().0.budget, tokens(50_000));
    assert_eq!(*projection.terms().1, change.hash());
}

#[test]
fn the_same_acceptance_before_the_terms_change_stands() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let change = scene.change_terms("ship the docs", tokens(50_000));
    let projection = agreed(&set_of(&scene.genesis, &[]), &[&invite, &join, &change]);
    assert_eq!(projection.members().len(), 2);
    assert_eq!(projection.status(&join.hash()), valid());
    assert_eq!(
        projection.invites()[0].state,
        InviteState::Joined { join: join.hash() }
    );
}

#[test]
fn a_terms_change_voids_every_pending_invite_naming_what_changed() {
    let mut scene = Scene::new();
    let (mina, joon) = (signer(2), signer(3));
    let first = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    let second = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&joon, &scene.terms));
    let topic = scene.change_terms("a new topic", scene.terms.budget);
    let both = scene.change_terms("another topic", tokens(7));
    let stale = scene.kira.push(
        &[],
        Kind::Invite,
        invite_body(&mina, &{
            let mut old = scene.terms.clone();
            old.topic = "ship the docs".to_owned();
            old
        }),
    );
    let projection = project(&set_of(
        &scene.genesis,
        &[&first, &second, &topic, &both, &stale],
    ));
    let void_by = |reason| {
        InviteState::Void(Void {
            reason,
            by: Some(topic.hash()),
        })
    };
    for invite in &projection.invites()[..2] {
        assert_eq!(
            invite.state,
            void_by(VoidReason::TermsChanged(TermsChange {
                topic: true,
                budget: false
            }))
        );
    }
    // A change of both says so; an invite on terms that are no longer in force is void at issue.
    assert_eq!(
        projection.status(&stale.hash()),
        voided(
            VoidReason::TermsChanged(TermsChange {
                topic: true,
                budget: true
            }),
            &both
        )
    );
}

#[test]
fn a_joining_member_or_an_unchanged_terms_entry_does_not_void_pending_invites() {
    let mut scene = Scene::new();
    let (mina, joon) = (signer(2), signer(3));
    let pending = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&joon, &scene.terms));
    let (invite, join) = scene.admit(&mina, "Mina");
    let same = scene.change_terms(&scene.terms.topic.clone(), scene.terms.budget);
    let projection = project(&set_of(&scene.genesis, &[&pending, &invite, &join, &same]));
    assert_eq!(projection.status(&same.hash()), valid());
    assert_eq!(projection.invites()[0].state, InviteState::Open);
}

#[test]
fn the_seventeenth_member_is_refused_when_two_joins_race_for_the_last_place() {
    let mut scene = Scene::new();
    let mut entries: Vec<VerifiedEntry> = Vec::new();
    for seed in 0..(MAX_MEMBERS as u8 - 2) {
        let (invite, join) = scene.admit(&signer(20 + seed), "Member");
        entries.push(invite);
        entries.push(join);
    }
    let (a, b) = (signer(100), signer(101));
    let invite_a = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&a, &scene.terms));
    let invite_b = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&b, &scene.terms));
    let accepted_a = acceptance(&a, &invite_a, scene.terms.digest(), "A");
    let accepted_b = acceptance(&b, &invite_b, scene.terms.digest(), "B");
    let join_a = scene.kira.push(&[], Kind::Join, join_body(&accepted_a));
    let join_b = scene.kira.push(&[], Kind::Join, join_body(&accepted_b));
    let post_a = Chain::member(signer(100), &join_a).say(&[], "a");
    let post_b = Chain::member(signer(101), &join_b).say(&[], "b");

    let mut base = set_of(&scene.genesis, &[]);
    for entry in &entries {
        base.insert(entry.clone()).expect("same room");
    }
    let projection = agreed(
        &base,
        &[&invite_a, &invite_b, &join_a, &join_b, &post_a, &post_b],
    );
    assert_eq!(projection.members().len(), MAX_MEMBERS);
    assert_eq!(projection.status(&join_a.hash()), valid());
    assert_eq!(
        projection.status(&join_b.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::RoomFull,
            by: None
        }))
    );
    assert_eq!(projection.status(&post_a.hash()), valid());
    assert!(matches!(
        projection.status(&post_b.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::NoMembership,
            ..
        }))
    ));
}

#[test]
fn a_place_freed_by_a_leave_counts_only_when_the_leave_is_in_the_join_s_past() {
    let build = |seen: bool| {
        let mut scene = Scene::new();
        let mut entries: Vec<VerifiedEntry> = Vec::new();
        let mut leaver: Option<Chain> = None;
        for seed in 0..(MAX_MEMBERS as u8 - 1) {
            let who = signer(20 + seed);
            let (invite, join) = scene.admit(&who, "Member");
            if seed == 0 {
                leaver = Some(Chain::member(signer(20), &join));
            }
            entries.push(invite);
            entries.push(join);
        }
        let mut leaver = leaver.expect("one member leaves");
        let leave = leaver.push(&[], Kind::Leave, json!({}));
        let newcomer = signer(100);
        let invite = scene
            .kira
            .push(&[], Kind::Invite, invite_body(&newcomer, &scene.terms));
        let accepted = acceptance(&newcomer, &invite, scene.terms.digest(), "New");
        let join = if seen {
            // Kira's own entry that depends on the leave comes first, so the join is after it.
            let note = scene.kira.say(&[&leave], "noted");
            entries.push(note);
            scene.kira.push(&[], Kind::Join, join_body(&accepted))
        } else {
            scene.kira.push(&[], Kind::Join, join_body(&accepted))
        };
        entries.push(leave);
        entries.push(invite);
        entries.push(join.clone());
        let mut set = set_of(&scene.genesis, &[]);
        for entry in entries {
            set.insert(entry).expect("same room");
        }
        (project(&set), join)
    };
    let (seen, join) = build(true);
    assert_eq!(seen.status(&join.hash()), valid());
    let (unseen, join) = build(false);
    assert_eq!(
        unseen.status(&join.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::RoomFull,
            by: None
        }))
    );
}

#[test]
fn an_entry_with_a_missing_cause_is_not_projected_until_the_cause_arrives() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let first = chain.say(&[], "first");
    let second = chain.say(&[], "second");

    // The join is missing: neither of Mina's entries has its past.
    let mut set = set_of(&scene.genesis, &[&invite, &second, &first]);
    let waiting = project(&set);
    assert!(waiting.posts().is_empty());
    let mut expected = vec![first.hash(), second.hash()];
    expected.sort();
    assert_eq!(waiting.excluded(), expected.as_slice());
    assert_eq!(waiting.status(&first.hash()), None);

    set.insert(join.clone()).expect("same room");
    let complete = project(&set);
    assert!(complete.excluded().is_empty());
    assert_eq!(complete.posts().len(), 2);
    assert_eq!(complete.posts()[0].text, "first");
    assert_eq!(complete.posts()[1].text, "second");
}

#[test]
fn a_gap_in_a_chain_keeps_everything_after_it_out() {
    let scene = Scene::new();
    let mut kira = scene.kira;
    let one = kira.say(&[], "one");
    let two = kira.say(&[], "two");
    let three = kira.say(&[], "three");
    let projection = project(&set_of(&scene.genesis, &[&one, &three]));
    assert_eq!(projection.posts().len(), 1);
    assert_eq!(projection.excluded(), &[three.hash()]);
    let projection = project(&set_of(&scene.genesis, &[&one, &two, &three]));
    assert_eq!(projection.posts().len(), 3);
}

#[test]
fn a_fork_voids_the_feed_from_the_fork_sequence_on_in_every_arrival_order() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let before = chain.say(&[], "before");
    let left = chain.build(&[], Kind::Chat, super::tests::text("left"));
    let right = chain.build(&[], Kind::Chat, super::tests::text("right"));
    chain.adopt(&left);
    let beyond = chain.say(&[], "beyond");
    // Kira saw the other branch, so the proof of the fork reaches her feed too.
    let saw_right = scene.kira.say(&[&right], "I saw right");
    let base = set_of(&scene.genesis, &[&invite, &join]);
    let projection = agreed(&base, &[&before, &left, &right, &beyond, &saw_right]);

    assert_eq!(projection.status(&before.hash()), valid());
    for fork in [&left, &right, &beyond] {
        let status = projection.status(&fork.hash());
        assert!(
            matches!(
                status,
                Some(EntryStatus::Void(Void {
                    reason: VoidReason::Equivocated,
                    by: Some(_)
                }))
            ),
            "{status:?}"
        );
    }
    assert_eq!(projection.status(&saw_right.hash()), valid());
    let found = projection.equivocations();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].author, chain.peer());
    assert_eq!(found[0].seq, 1);
    let mut proof = [left.hash(), right.hash()];
    proof.sort();
    assert_eq!(found[0].entries, proof);
    assert_eq!(projection.members()[1].equivocated, Some(1));
    assert_eq!(projection.members()[1].state, MemberState::Current);
}

#[test]
fn a_creator_fork_voids_the_creator_feed_from_the_fork_on() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let one = scene.kira.build(&[], Kind::Chat, super::tests::text("one"));
    let other = scene
        .kira
        .build(&[], Kind::Chat, super::tests::text("other"));
    scene.kira.adopt(&one);
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&mina.identity().peer_id));
    let projection = project(&set_of(
        &scene.genesis,
        &[&invite, &join, &one, &other, &removal],
    ));
    assert_eq!(projection.status(&join.hash()), valid());
    for entry in [&one, &other, &removal] {
        assert!(matches!(
            projection.status(&entry.hash()),
            Some(EntryStatus::Void(Void {
                reason: VoidReason::Equivocated,
                ..
            }))
        ));
    }
    // The voided removal has no effect.
    assert_eq!(projection.members()[1].state, MemberState::Current);
}

#[test]
fn an_entry_judged_earlier_is_judged_again_when_a_later_entry_changes_its_authority() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let base = set_of(&scene.genesis, &[&invite, &join, &post]);
    assert_eq!(project(&base).status(&post.hash()), valid());

    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&chain.peer()));
    let mut later = base.clone();
    later.insert(removal.clone()).expect("same room");
    assert_eq!(
        project(&later).status(&post.hash()),
        voided(VoidReason::Removed, &removal)
    );
}

#[test]
fn refused_entries_never_change_authority() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let plain = project(&set_of(&scene.genesis, &[&invite, &join, &post]));

    let by_mina = chain.push(
        &[],
        Kind::Refused,
        refused_body(&join, RefusalReason::NotAuthority),
    );
    let by_kira = scene.kira.push(
        &[],
        Kind::Refused,
        refused_body(&post, RefusalReason::Removed),
    );
    let with = project(&set_of(
        &scene.genesis,
        &[&invite, &join, &post, &by_mina, &by_kira],
    ));
    assert_eq!(with.members(), plain.members());
    assert_eq!(with.invites(), plain.invites());
    assert_eq!(with.terms(), plain.terms());
    assert_eq!(with.posts(), plain.posts());
    assert_eq!(with.refusals().len(), 2);
}

#[test]
fn an_expired_invite_shows_the_inviters_refusal_and_never_outranks_a_join() {
    let mut scene = Scene::new();
    let (mina, joon) = (signer(2), signer(3));
    let open = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    let expired = scene.kira.push(
        &[],
        Kind::Refused,
        refused_body(&open, RefusalReason::Expired),
    );
    let (joined, join) = scene.admit(&joon, "Joon");
    let late = scene.kira.push(
        &[],
        Kind::Refused,
        refused_body(&joined, RefusalReason::Expired),
    );
    let third = signer(4);
    let last = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&third, &scene.terms));
    let mut chain = Chain::member(signer(3), &join);
    let stranger = chain.push(
        &[&last],
        Kind::Refused,
        refused_body(&last, RefusalReason::Expired),
    );
    let projection = project(&set_of(
        &scene.genesis,
        &[&open, &expired, &joined, &join, &late, &last, &stranger],
    ));
    let states: Vec<InviteState> = projection.invites().iter().map(|i| i.state).collect();
    assert_eq!(
        states,
        vec![
            InviteState::Expired {
                refusal: expired.hash()
            },
            InviteState::Joined { join: join.hash() },
            // A refusal by anyone but the inviter shows nothing on its own.
            InviteState::Open,
        ]
    );
}

#[test]
fn a_set_refuses_another_rooms_entries_and_needs_a_genesis() {
    let scene = Scene::new();
    let other = super::tests::genesis(&signer(1), 99);
    let foreign = Chain::creator(signer(1), &other).build(&[], Kind::Chat, super::tests::text("x"));
    let mut set = set_of(&scene.genesis, &[]);
    assert_eq!(set.insert(foreign), Err(super::fold::SetError::OtherRoom));
    let chat =
        Chain::creator(signer(1), &scene.genesis).build(&[], Kind::Chat, super::tests::text("x"));
    assert_eq!(
        VerifiedSet::new(&chat).unwrap_err(),
        super::fold::SetError::NotGenesis
    );
}

// ── the record layer ─────────────────────────────────────────────────────────────────────────

fn head_of(chain: &Chain, entry: &VerifiedEntry) -> HeadRef {
    HeadRef {
        author: chain.peer(),
        membership: chain.key().membership,
        seq: entry.entry().seq,
        entry: entry.hash(),
    }
}

struct Trio {
    scene: Scene,
    mina: Chain,
    joon: Chain,
    base: Vec<VerifiedEntry>,
}

fn trio() -> Trio {
    let mut scene = Scene::new();
    let (invite_m, join_m) = scene.admit(&signer(2), "Mina");
    let (invite_j, join_j) = scene.admit(&signer(3), "Joon");
    Trio {
        mina: Chain::member(signer(2), &join_m),
        joon: Chain::member(signer(3), &join_j),
        base: vec![invite_m, join_m, invite_j, join_j],
        scene,
    }
}

fn project_with(trio: &Trio, entries: &[&VerifiedEntry]) -> VerifiedSet {
    let mut set = set_of(&trio.scene.genesis, &[]);
    for entry in trio.base.iter().chain(entries.iter().copied()) {
        set.insert(entry.clone()).expect("same room");
    }
    set
}

#[test]
fn an_outcome_is_pending_stored_or_refused_per_member_and_nothing_aggregates_them() {
    let mut trio = trio();
    let post = trio.scene.kira.say(&[], "hello");
    let (mina_peer, joon_peer) = (trio.mina.peer(), trio.joon.peer());

    let mut set = project_with(&trio, &[&post]);
    let pending = project(&set);
    for peer in [&mina_peer, &joon_peer, &trio.scene.kira.peer()] {
        assert_eq!(
            record_outcome(&pending, post.hash(), peer.clone()),
            RecordOutcome::Pending
        );
    }

    // Mina's own statement covers the post: stored for Mina and for nobody else.
    let mina_ack = trio.mina.say(&[&post], "got it");
    set.insert(mina_ack.clone()).expect("same room");
    let statement = sign_heads(
        &trio.mina.signer,
        trio.scene.room(),
        vec![
            head_of(&trio.mina, &mina_ack),
            head_of(&trio.scene.kira, &post),
        ],
        20,
    )
    .expect("statement signs");
    set.insert_heads(verify_heads(statement.as_bytes()).expect("verifies"))
        .expect("same room");
    let stored = project(&set);
    assert_eq!(
        record_outcome(&stored, post.hash(), mina_peer.clone()),
        RecordOutcome::Stored
    );
    assert_eq!(
        record_outcome(&stored, post.hash(), joon_peer.clone()),
        RecordOutcome::Pending
    );

    // Joon signs a refusal: it wins over a statement of his that would cover the post.
    let refusal = trio.joon.push(
        &[&post],
        Kind::Refused,
        refused_body(&post, RefusalReason::NotMember),
    );
    set.insert(refusal.clone()).expect("same room");
    let joon_statement = sign_heads(
        &trio.joon.signer,
        trio.scene.room(),
        vec![
            head_of(&trio.joon, &refusal),
            head_of(&trio.scene.kira, &post),
        ],
        21,
    )
    .expect("statement signs");
    set.insert_heads(verify_heads(joon_statement.as_bytes()).expect("verifies"))
        .expect("same room");
    let refused = project(&set);
    assert_eq!(
        record_outcome(&refused, post.hash(), joon_peer),
        RecordOutcome::Refused(RefusalReason::NotMember)
    );
    assert_eq!(
        record_outcome(&refused, post.hash(), mina_peer),
        RecordOutcome::Stored
    );
}

#[test]
fn only_a_members_own_statement_whose_chain_holds_the_entry_counts() {
    let mut trio = trio();
    let first = trio.scene.kira.say(&[], "first");
    let second = trio.scene.kira.say(&[], "second");
    let mut set = project_with(&trio, &[&first, &second]);

    // A head at a later seq of the same feed covers the earlier entries on its chain.
    let later = sign_heads(
        &trio.mina.signer,
        trio.scene.room(),
        vec![head_of(&trio.scene.kira, &second)],
        30,
    )
    .expect("signs");
    set.insert_heads(verify_heads(later.as_bytes()).expect("verifies"))
        .expect("same room");
    let kira_peer = trio.scene.kira.peer();
    let projection = project(&set);
    let mina_peer = trio.mina.peer();
    for entry in [&first, &second] {
        assert_eq!(
            record_outcome(&projection, entry.hash(), mina_peer.clone()),
            RecordOutcome::Stored
        );
    }
    // The author's own host has not attested anything.
    assert_eq!(
        record_outcome(&projection, first.hash(), kira_peer),
        RecordOutcome::Pending
    );

    // A stranger's statement is not a member's evidence.
    let stranger = signer(77);
    let forged = sign_heads(
        &stranger,
        trio.scene.room(),
        vec![head_of(&trio.scene.kira, &second)],
        40,
    )
    .expect("signs");
    set.insert_heads(verify_heads(forged.as_bytes()).expect("verifies"))
        .expect("same room");
    assert_eq!(
        record_outcome(
            &project(&set),
            second.hash(),
            stranger.identity().peer_id.clone()
        ),
        RecordOutcome::Pending
    );

    // A head claiming a seq its entry does not have, or an entry not held, covers nothing.
    let wrong_seq = HeadRef {
        seq: 9,
        ..head_of(&trio.scene.kira, &second)
    };
    let unheld = HeadRef {
        author: trio.mina.peer(),
        membership: trio.mina.key().membership,
        seq: 0,
        entry: EntryHash::from_hash(super::object::Hash32::of(b"nowhere")),
    };
    let joon_peer = trio.joon.peer();
    let lies = sign_heads(
        &trio.joon.signer,
        trio.scene.room(),
        vec![wrong_seq, unheld],
        50,
    )
    .expect("signs");
    set.insert_heads(verify_heads(lies.as_bytes()).expect("verifies"))
        .expect("same room");
    assert_eq!(
        record_outcome(&project(&set), first.hash(), joon_peer),
        RecordOutcome::Pending
    );
}

#[test]
fn the_later_statement_of_an_attester_replaces_the_earlier_in_any_order() {
    let mut trio = trio();
    let post = trio.scene.kira.say(&[], "post");
    let early = sign_heads(&trio.mina.signer, trio.scene.room(), Vec::new(), 1).expect("signs");
    let late = sign_heads(
        &trio.mina.signer,
        trio.scene.room(),
        vec![head_of(&trio.scene.kira, &post)],
        2,
    )
    .expect("signs");
    let (early, late) = (
        verify_heads(early.as_bytes()).expect("verifies"),
        verify_heads(late.as_bytes()).expect("verifies"),
    );
    let mut forward = project_with(&trio, &[&post]);
    assert!(forward.insert_heads(early.clone()).expect("room"));
    assert!(forward.insert_heads(late.clone()).expect("room"));
    let mut backward = project_with(&trio, &[&post]);
    assert!(backward.insert_heads(late).expect("room"));
    assert!(!backward.insert_heads(early).expect("room"));
    assert_eq!(project(&forward), project(&backward));
    assert_eq!(
        record_outcome(&project(&forward), post.hash(), trio.mina.peer()),
        RecordOutcome::Stored
    );
}

#[test]
fn head_statements_are_closed_signed_objects() {
    let scene = Scene::new();
    let kira = signer(1);
    let head = HeadRef {
        author: kira.identity().peer_id.clone(),
        membership: *scene.room().as_hash(),
        seq: 0,
        entry: scene.genesis.hash(),
    };
    let signed = sign_heads(&kira, scene.room(), vec![head.clone()], 7).expect("signs");
    let verified = verify_heads(signed.as_bytes()).expect("verifies");
    assert_eq!(verified.attester(), &kira.identity().peer_id);
    assert_eq!(verified.refs(), std::slice::from_ref(&head));
    assert_eq!(verified.at_ms(), 7);

    // A changed byte, a different encoding, a foreign key and a duplicated feed are refused.
    let mut text = String::from_utf8(signed.as_bytes().to_vec()).expect("UTF-8");
    text = text.replace("\"at_ms\":7", "\"at_ms\":8");
    assert_eq!(
        verify_heads(text.as_bytes()).unwrap_err(),
        ObjectError::BadSignature
    );
    let mut padded = signed.as_bytes().to_vec();
    padded.push(b' ');
    assert_eq!(
        verify_heads(&padded).unwrap_err(),
        ObjectError::Noncanonical
    );
    assert!(sign_heads(&kira, scene.room(), vec![head.clone(), head], 7).is_err());
    let stranger = signer(9);
    let mut forged: serde_json::Value = serde_json::from_slice(signed.as_bytes()).expect("JSON");
    forged["attester"] = serde_json::to_value(&stranger.identity().peer_id).expect("peer id");
    assert_eq!(
        verify_heads(&serde_json::to_vec(&forged).expect("encodes")).unwrap_err(),
        ObjectError::KeyNotAuthor
    );
}

//! Tests of the talk rules of the fold (Story 28.2, unit U2). They drive `fold` over entries
//! signed by `sign_entry` at version 2; nothing here builds a projection by hand.

use serde_json::json;

use super::fold::{EntryStatus, Projection, Void, VoidReason, fold};
use super::object::{Actor, EntryHash, VerifiedEntry, WakeClass};
use super::profile::Kind;
use super::talk_tests::{Trio, mediator_body, proposal_body, summary_body};
use super::tests::{Scene, permutations, remove_body, signer};

fn voided(reason: VoidReason, by: Option<&VerifiedEntry>) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: by.map(VerifiedEntry::hash),
    }))
}

fn status(projection: &Projection, entry: &VerifiedEntry) -> Option<EntryStatus> {
    projection.status(&entry.hash())
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

// ── chat ─────────────────────────────────────────────────────────────────────────────────────

#[test]
fn an_operators_chat_is_valid_for_any_member_and_keeps_its_names_and_reply() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let first = t.kira.operator_chat(&[], "hello", &[], None);
    let second = t
        .joon
        .operator_chat(&[&first], "@mina a question", &[&mina], Some(&first));
    let third = t.mina.operator_chat(&[], "unaddressed", &[], None);

    let projection = t.project(&[&first, &second, &third]);
    for entry in [&first, &second, &third] {
        assert_eq!(status(&projection, entry), valid());
    }
    let post = projection
        .posts()
        .iter()
        .find(|post| post.entry == second.hash())
        .expect("the post is listed");
    assert_eq!(post.author, joon);
    assert_eq!(post.names, vec![mina]);
    assert_eq!(post.reply_to, Some(first.hash()));
    assert_eq!(post.actor, Actor::Operator);
}

#[test]
fn an_agent_chat_is_valid_only_as_the_answer_to_its_naming_or_from_the_mediator() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let naming = t
        .kira
        .operator_chat(&[], "@mina what do you think?", &[&mina], None);

    let answer = t.mina.agent_chat(&[&naming], "this", &[], Some(&naming));
    let unprompted = t.joon.agent_chat(&[&naming], "me too", &[], None);
    let unnamed_answer = t.joon.agent_chat(&[&naming], "and me", &[], Some(&naming));
    let projection = t.project(&[&naming, &answer, &unprompted, &unnamed_answer]);

    assert_eq!(status(&projection, &answer), valid());
    assert_eq!(
        status(&projection, &unprompted),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(
        status(&projection, &unnamed_answer),
        voided(VoidReason::Unaddressed, Some(&naming))
    );
    // The creator's agent is the mediator until the creator says otherwise.
    assert_eq!(projection.mediator(), &t.kira.peer());
    let kira_speaks = t
        .kira
        .agent_chat(&[], "a word from the mediator", &[&joon], None);
    let projection = t.project(&[&naming, &kira_speaks]);
    assert_eq!(status(&projection, &kira_speaks), valid());
}

#[test]
fn an_answer_must_have_its_naming_in_its_authors_causal_past() {
    let mut t = Trio::new();
    let mina = t.mina.peer();
    let naming = t.kira.operator_chat(&[], "@mina?", &[&mina], None);

    // Mina's host never saw the naming: it cannot have answered it.
    let blind = t.mina.agent_chat(&[], "answer", &[], Some(&naming));
    let projection = t.project(&[&naming, &blind]);
    assert_eq!(
        status(&projection, &blind),
        voided(VoidReason::UnknownReply, Some(&naming))
    );

    let mut t = Trio::new();
    let naming = t.kira.operator_chat(&[], "@mina?", &[&mina], None);
    let seen = t.mina.agent_chat(&[&naming], "answer", &[], Some(&naming));
    let projection = t.project(&[&naming, &seen]);
    assert_eq!(status(&projection, &seen), valid());
}

#[test]
fn an_answer_to_nothing_or_to_a_void_chat_is_unknown_reply() {
    let mut t = Trio::new();
    let mina = t.mina.peer();
    let stray = t.joon.agent_chat(&[], "nobody asked", &[], None);
    let naming = t.kira.operator_chat(&[], "@mina?", &[&mina], None);
    let missing = super::object::EntryHash::from_hash(super::object::Hash32::of(b"missing"));
    let to_missing = t.mina.push(
        Actor::Agent,
        &[&naming],
        Kind::Chat,
        json!({"text": "ok", "names": [], "reply_to": missing}),
    );
    let to_void = t
        .mina
        .agent_chat(&[&stray, &naming], "ok", &[], Some(&stray));
    let projection = t.project(&[&stray, &naming, &to_missing, &to_void]);

    assert_eq!(
        status(&projection, &stray),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(
        status(&projection, &to_missing),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::UnknownReply,
            by: Some(missing)
        }))
    );
    assert_eq!(
        status(&projection, &to_void),
        voided(VoidReason::UnknownReply, Some(&stray))
    );
}

#[test]
fn an_author_answers_one_naming_at_most_four_times() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let naming = t
        .kira
        .operator_chat(&[], "@mina @joon", &[&mina, &joon], None);
    let mut mine = Vec::new();
    for round in 0..5 {
        let words = format!("answer {round}");
        mine.push(t.mina.agent_chat(&[&naming], &words, &[], Some(&naming)));
    }
    let theirs = t
        .joon
        .agent_chat(&[&naming], "one answer", &[], Some(&naming));
    let mut all: Vec<&VerifiedEntry> = mine.iter().collect();
    all.push(&naming);
    all.push(&theirs);
    let projection = t.project(&all);

    for entry in &mine[..4] {
        assert_eq!(status(&projection, entry), valid());
    }
    assert_eq!(
        status(&projection, &mine[4]),
        voided(VoidReason::Unaddressed, Some(&naming))
    );
    assert_eq!(status(&projection, &theirs), valid());
}

// ── the mediator ─────────────────────────────────────────────────────────────────────────────

#[test]
fn the_creator_names_a_mediator_and_only_what_comes_after_it_in_a_past_follows_it() {
    let mut t = Trio::new();
    let (kira, mina) = (t.kira.peer(), t.mina.peer());
    let before = t.kira.agent_chat(&[], "as mediator", &[], None);
    let early = t.mina.agent_chat(&[], "concurrent", &[], None);
    let change = t
        .kira
        .push(Actor::Operator, &[], Kind::Mediator, mediator_body(&mina));
    let after = t.kira.agent_chat(&[], "no longer", &[], None);
    let spoken = t
        .mina
        .agent_chat(&[&change], "as the new mediator", &[], None);
    let projection = t.project(&[&before, &early, &change, &after, &spoken]);

    assert_eq!(status(&projection, &change), valid());
    assert_eq!(projection.mediator(), &mina);
    assert_eq!(status(&projection, &before), valid());
    assert_eq!(status(&projection, &spoken), valid());
    assert_eq!(
        status(&projection, &after),
        voided(VoidReason::Unaddressed, None)
    );
    // Mina's first word did not have the change in its past: the creator was the mediator.
    assert_eq!(
        status(&projection, &early),
        voided(VoidReason::Unaddressed, None)
    );
    assert_ne!(projection.mediator(), &kira);
}

#[test]
fn only_the_creator_names_a_mediator_and_only_a_member() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let by_member = t
        .mina
        .push(Actor::Operator, &[], Kind::Mediator, mediator_body(&joon));
    let stranger = signer(9).identity().peer_id.clone();
    let of_stranger = t.kira.push(
        Actor::Operator,
        &[],
        Kind::Mediator,
        mediator_body(&stranger),
    );
    let projection = t.project(&[&by_member, &of_stranger]);

    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotAuthority, None)
    );
    assert_eq!(
        status(&projection, &of_stranger),
        voided(VoidReason::NotAMember, None)
    );
    assert_eq!(projection.mediator(), &t.kira.peer());
    assert_ne!(projection.mediator(), &mina);
}

#[test]
fn a_mediator_who_lost_the_place_gives_the_role_back_to_the_creator() {
    let mut t = Trio::new();
    let mina = t.mina.peer();
    let change = t
        .kira
        .push(Actor::Operator, &[], Kind::Mediator, mediator_body(&mina));
    let projection = t.project(&[&change]);
    assert_eq!(projection.mediator(), &mina);

    let removal = t
        .kira
        .push(Actor::Operator, &[], Kind::Remove, remove_body(&mina));
    let projection = t.project(&[&change, &removal]);
    assert_eq!(status(&projection, &removal), valid());
    assert_eq!(projection.mediator(), &t.kira.peer());
}

// ── summaries and proposals ──────────────────────────────────────────────────────────────────

#[test]
fn a_summary_counts_only_from_the_mediator() {
    let mut t = Trio::new();
    let question = t.joon.operator_chat(&[], "what do we ship?", &[], None);
    let by_mediator = t.kira.push(
        Actor::Agent,
        &[&question],
        Kind::Summary,
        summary_body("ship the docs", &[&question]),
    );
    let by_member = t.mina.push(
        Actor::Operator,
        &[&question],
        Kind::Summary,
        summary_body("ship nothing", &[&question]),
    );
    let projection = t.project(&[&question, &by_mediator, &by_member]);

    assert_eq!(status(&projection, &by_mediator), valid());
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotMediator, None)
    );
    let [summary] = projection.summaries() else {
        panic!("one summary, got {:?}", projection.summaries());
    };
    assert_eq!(summary.entry, by_mediator.hash());
    assert_eq!(summary.text, "ship the docs");
    assert_eq!(summary.covers, vec![question.hash()]);
}

#[test]
fn a_close_proposal_names_a_discussion_in_its_past_and_is_for_the_opener() {
    let mut t = Trio::new();
    let joon = t.joon.peer();
    let root = t
        .joon
        .operator_chat(&[], "should we close the docs task?", &[], None);
    let reply = t
        .kira
        .operator_chat(&[&root], "I think so", &[], Some(&root));
    let proposal = t.kira.push(
        Actor::Agent,
        &[],
        Kind::CloseProposal,
        proposal_body(&reply.hash(), Some("nothing is left")),
    );
    let elsewhere = EntryHash::from_hash(super::object::Hash32::of(b"elsewhere"));
    let to_nothing = t.kira.push(
        Actor::Agent,
        &[],
        Kind::CloseProposal,
        proposal_body(&elsewhere, None),
    );
    let by_member = t.mina.push(
        Actor::Agent,
        &[&reply],
        Kind::CloseProposal,
        proposal_body(&reply.hash(), None),
    );
    let projection = t.project(&[&root, &reply, &proposal, &to_nothing, &by_member]);

    assert_eq!(status(&projection, &proposal), valid());
    assert_eq!(
        status(&projection, &to_nothing),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::UnknownDiscussion,
            by: Some(elsewhere)
        }))
    );
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotMediator, None)
    );
    let [found] = projection.proposals() else {
        panic!("one proposal, got {:?}", projection.proposals());
    };
    assert_eq!(found.discussion, reply.hash());
    assert_eq!(found.opener, joon, "the root of the reply chain opened it");
    assert_eq!(found.note.as_deref(), Some("nothing is left"));
    // Nothing is closed by it: both chats stand.
    assert_eq!(status(&projection, &root), valid());
    assert_eq!(status(&projection, &reply), valid());
}

// ── wake evidence ────────────────────────────────────────────────────────────────────────────

#[test]
fn a_wake_is_valid_from_the_named_member_for_a_naming_in_its_past_three_times() {
    let mut t = Trio::new();
    let mina = t.mina.peer();
    let naming = t.kira.operator_chat(&[], "@mina", &[&mina], None);
    let a = t.mina.wake(&[&naming], &naming.hash(), WakeClass::Queued);
    let b = t.mina.wake(&[], &naming.hash(), WakeClass::Admitted);
    let c = t.mina.wake(&[], &naming.hash(), WakeClass::Unknown);
    let d = t.mina.wake(&[], &naming.hash(), WakeClass::Refused);
    let not_named = t.joon.wake(&[&naming], &naming.hash(), WakeClass::Queued);
    let unknown = EntryHash::from_hash(super::object::Hash32::of(b"no such naming"));
    let to_nothing = t.joon.wake(&[], &unknown, WakeClass::Queued);
    let projection = t.project(&[&naming, &a, &b, &c, &d, &not_named, &to_nothing]);

    for entry in [&a, &b, &c] {
        assert_eq!(status(&projection, entry), valid());
    }
    assert_eq!(
        status(&projection, &d),
        voided(VoidReason::WakeExcess, Some(&naming))
    );
    assert_eq!(
        status(&projection, &not_named),
        voided(VoidReason::Unaddressed, Some(&naming))
    );
    assert_eq!(
        status(&projection, &to_nothing),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::UnknownReply,
            by: Some(unknown)
        }))
    );
    let classes: Vec<WakeClass> = projection
        .wakes_for(&naming.hash())
        .map(|wake| wake.class)
        .collect();
    assert_eq!(
        classes,
        vec![WakeClass::Queued, WakeClass::Admitted, WakeClass::Unknown]
    );
    assert!(
        projection
            .wakes_for(&naming.hash())
            .all(|wake| wake.author == mina)
    );
    assert_eq!(projection.wakes_for(&unknown).count(), 0);
}

// ── order and version 1 ──────────────────────────────────────────────────────────────────────

#[test]
fn every_arrival_order_gives_one_projection() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let naming = t.kira.operator_chat(&[], "@mina", &[&mina], None);
    let change = t
        .kira
        .push(Actor::Operator, &[], Kind::Mediator, mediator_body(&joon));
    let answer = t.mina.agent_chat(&[&naming], "answer", &[], Some(&naming));
    let stray = t.mina.agent_chat(&[], "stray", &[], None);
    let spoken = t.joon.agent_chat(&[&change], "mediating", &[], None);
    let summary = t.joon.push(
        Actor::Agent,
        &[&answer],
        Kind::Summary,
        summary_body("done", &[&answer]),
    );
    let wake = t.mina.wake(&[], &naming.hash(), WakeClass::Admitted);
    let all = [&naming, &change, &answer, &stray, &spoken, &summary, &wake];

    let mut first: Option<Projection> = None;
    for order in permutations(&all) {
        let mut set = t.set(&[]);
        for entry in order {
            set.insert(entry.clone()).expect("same room");
        }
        let projection = fold(&set, t.profile());
        match &first {
            None => first = Some(projection),
            Some(known) => assert_eq!(*known, projection),
        }
    }
    let projection = first.expect("at least one order");
    assert_eq!(status(&projection, &answer), valid());
    assert_eq!(
        status(&projection, &stray),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(status(&projection, &spoken), valid());
    assert_eq!(status(&projection, &summary), valid());
    assert_eq!(status(&projection, &wake), valid());
    assert_eq!(projection.mediator(), &joon);
}

#[test]
fn a_version_one_room_has_no_talk() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    let hello = scene.kira.say(&[], "hello");
    let set = super::tests::set_of(&scene.genesis, &[&invite, &join, &hello]);
    let projection = fold(
        &set,
        super::profile::Profile::for_genesis(1).expect("version 1"),
    );

    assert_eq!(projection.mediator(), &scene.kira.peer());
    assert!(projection.summaries().is_empty());
    assert!(projection.proposals().is_empty());
    assert_eq!(projection.wakes_for(&hello.hash()).count(), 0);
    let [post] = projection.posts() else {
        panic!("one post, got {:?}", projection.posts());
    };
    assert!(post.names.is_empty());
    assert_eq!(post.reply_to, None);
    assert_eq!(post.status, EntryStatus::Valid);
}

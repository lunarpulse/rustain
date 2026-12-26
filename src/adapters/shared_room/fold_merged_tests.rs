//! The room that talks and outlives its creator (the newest profile): where the rules of the two
//! stories meet. A succession moves the creator, and with it the mediator the room has when
//! nobody was named; a mediator the creator named stays through it; the rules of authority and
//! of talk fold the same entries to one projection in every arrival order. They drive `fold`
//! over entries signed by `sign_entry`.

use serde_json::Value;

use super::authority_tests::{Feed, Room3, status_of};
use super::fold::{Phase, Void};
use super::object::{ChatBodyV2, SummaryBody};
use super::profile::Profile;
use super::talk_tests::{mediator_body, summary_body};
use super::tests::{permutations, set_of, signer};
use super::*;
use crate::domain::models::PeerId;

/// The newest room protocol version: both profiles' kinds.
const V4: u16 = 4;

fn project(room: &Room3, entries: &[&VerifiedEntry]) -> Projection {
    fold(
        &set_of(&room.genesis, entries),
        Profile::for_genesis(V4).expect("the newest profile"),
    )
}

/// An entry an agent writes.
fn by_agent(feed: &mut Feed, deps: &[&VerifiedEntry], kind: Kind, body: Value) -> VerifiedEntry {
    let entry = feed
        .try_build(deps, Actor::Agent, kind, body)
        .expect("entry signs");
    feed.adopt(&entry);
    entry
}

fn summary_by(feed: &mut Feed, deps: &[&VerifiedEntry], words: &str) -> VerifiedEntry {
    by_agent(feed, deps, Kind::Summary, summary_body(words, &[]))
}

fn voided(reason: VoidReason, by: Option<&VerifiedEntry>) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: by.map(VerifiedEntry::hash),
    }))
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

/// Kira creates a room of the newest profile; Mina and Joon are admitted.
struct Quad {
    room: Room3,
    mina: Feed,
    joon: Feed,
    base: Vec<VerifiedEntry>,
}

fn quad() -> Quad {
    let mut room = Room3::at(V4);
    let (mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (joon, joon_invite, joon_join) = room.admit(&signer(3), "Joon");
    Quad {
        room,
        mina,
        joon,
        base: vec![mina_invite, mina_join, joon_invite, joon_join],
    }
}

impl Quad {
    fn with(&self, more: &[&VerifiedEntry]) -> Vec<VerifiedEntry> {
        self.base
            .iter()
            .chain(more.iter().copied())
            .cloned()
            .collect()
    }

    fn project(&self, more: &[&VerifiedEntry]) -> Projection {
        let all = self.with(more);
        project(&self.room, &all.iter().collect::<Vec<_>>())
    }

    /// Fold the room with `more` arriving in every order; all orders must agree.
    fn agreed(&self, more: &[&VerifiedEntry]) -> Projection {
        let mut first: Option<Projection> = None;
        for order in permutations(more) {
            let projection = self.project(&order);
            match &first {
                None => first = Some(projection),
                Some(known) => assert_eq!(*known, projection, "an arrival order changed the fold"),
            }
        }
        first.expect("at least one order")
    }
}

#[test]
fn a_succession_makes_the_successor_the_default_mediator() {
    let mut q = quad();
    let (kira, mina) = (q.room.kira.peer(), q.mina.peer());
    let before = q.project(&[]);
    assert_eq!(before.mediator(), &kira, "the creator mediates until told");

    let succession = q.room.kira.succeed(&[], &mina);
    let from_mina = summary_by(&mut q.mina, &[&succession], "decided: ship it");
    let from_kira = summary_by(&mut q.room.kira, &[], "a word from the former creator");
    let projection = q.agreed(&[&succession, &from_mina, &from_kira]);

    assert_eq!(projection.creator(), &mina);
    assert_eq!(projection.mediator(), &mina);
    assert_eq!(status_of(&projection, &from_mina), valid());
    assert_eq!(
        status_of(&projection, &from_kira),
        voided(VoidReason::Left, Some(&succession)),
        "after the succession the former creator is no member, let alone the mediator"
    );
    let authors: Vec<&PeerId> = projection
        .summaries()
        .iter()
        .map(|summary| &summary.author)
        .collect();
    assert_eq!(authors, [&mina]);
}

#[test]
fn a_summary_that_does_not_know_the_succession_is_still_the_creators_of_its_time() {
    let mut q = quad();
    let mina = q.mina.peer();
    // Kira summarises before she hands the room over; the entry does not have the succession
    // in its past and the creator of its time is Kira.
    let early = summary_by(&mut q.room.kira, &[], "before the hand-over");
    let succession = q.room.kira.succeed(&[], &mina);
    let projection = q.agreed(&[&early, &succession]);
    assert_eq!(status_of(&projection, &early), valid());
    assert_eq!(projection.mediator(), &mina);
}

#[test]
fn a_mediator_the_creator_named_stays_through_a_succession() {
    let mut q = quad();
    let (mina, joon) = (q.mina.peer(), q.joon.peer());
    let named = q.room.kira.push(&[], Kind::Mediator, mediator_body(&joon));
    let succession = q.room.kira.succeed(&[], &mina);
    let from_joon = summary_by(&mut q.joon, &[&succession], "from the one Kira named");
    let from_mina = summary_by(&mut q.mina, &[&succession], "from the new creator");
    let projection = q.agreed(&[&named, &succession, &from_joon, &from_mina]);

    assert_eq!(projection.creator(), &mina);
    assert_eq!(
        projection.mediator(),
        &joon,
        "the choice outlives the creator"
    );
    assert_eq!(status_of(&projection, &named), valid());
    assert_eq!(status_of(&projection, &from_joon), valid());
    assert_eq!(
        status_of(&projection, &from_mina),
        voided(VoidReason::NotMediator, None),
        "the successor does not mediate while the choice stands"
    );
}

#[test]
fn the_successor_may_name_a_mediator_of_her_own() {
    let mut q = quad();
    let (mina, joon) = (q.mina.peer(), q.joon.peer());
    let named = q.room.kira.push(&[], Kind::Mediator, mediator_body(&joon));
    let succession = q.room.kira.succeed(&[], &mina);
    let renamed = q
        .mina
        .push(&[&succession], Kind::Mediator, mediator_body(&mina));
    let late_joon = summary_by(&mut q.joon, &[&renamed], "after the new choice");
    let mine = summary_by(&mut q.mina, &[], "from the creator");
    let projection = q.agreed(&[&named, &succession, &renamed, &late_joon, &mine]);

    assert_eq!(status_of(&projection, &renamed), valid());
    assert_eq!(projection.mediator(), &mina);
    assert_eq!(
        status_of(&projection, &late_joon),
        voided(VoidReason::NotMediator, None),
        "a summary that has the new choice in its past is judged by it"
    );
    assert_eq!(status_of(&projection, &mine), valid());
}

#[test]
fn a_mediator_entry_of_a_former_creator_after_the_succession_is_void() {
    let mut q = quad();
    let (mina, joon) = (q.mina.peer(), q.joon.peer());
    let succession = q.room.kira.succeed(&[], &mina);
    let late = q.room.kira.push(&[], Kind::Mediator, mediator_body(&joon));
    let projection = q.agreed(&[&succession, &late]);

    assert_eq!(
        status_of(&projection, &late),
        voided(VoidReason::Succeeded, Some(&succession))
    );
    assert_eq!(
        projection.mediator(),
        &mina,
        "the room keeps its creator's agent"
    );
}

#[test]
fn a_co_operator_cannot_name_a_mediator() {
    let mut q = quad();
    let (mina, joon) = (q.mina.peer(), q.joon.peer());
    let appoint = q.room.kira.appoint(&[], &mina);
    let attempt = q
        .mina
        .push(&[&appoint], Kind::Mediator, mediator_body(&joon));
    let projection = q.agreed(&[&appoint, &attempt]);

    assert_eq!(
        status_of(&projection, &attempt),
        voided(VoidReason::NotAuthority, None)
    );
    assert_eq!(projection.mediator(), &q.room.kira.peer());
}

#[test]
fn a_mediator_who_was_removed_gives_the_role_to_the_creator_the_room_has() {
    let mut q = quad();
    let (mina, joon) = (q.mina.peer(), q.joon.peer());
    let named = q.room.kira.push(&[], Kind::Mediator, mediator_body(&joon));
    let succession = q.room.kira.succeed(&[], &mina);
    let removal = q.mina.remove(&[&succession], &joon);
    let after = summary_by(&mut q.mina, &[], "the new creator again");
    let projection = q.agreed(&[&named, &succession, &removal, &after]);

    assert_eq!(projection.mediator(), &mina);
    assert_eq!(status_of(&projection, &after), valid());
}

#[test]
fn an_archive_ends_what_the_room_was_saying() {
    let mut q = quad();
    let (kira, joon) = (q.room.kira.peer(), q.joon.peer());
    let named = q.room.kira.push(&[], Kind::Mediator, mediator_body(&kira));
    let archive = q.room.kira.archive(&[]);
    // Joon's host had not heard: its words are concurrent with the archive.
    let unaware = q.joon.push(
        &[&named],
        Kind::Chat,
        ChatBodyV2 {
            text: "still here".to_owned(),
            names: Vec::new(),
            reply_to: None,
        }
        .to_value()
        .expect("chat body"),
    );
    let summary = by_agent(
        &mut q.joon,
        &[],
        Kind::Summary,
        SummaryBody {
            text: "late".to_owned(),
            covers: Vec::new(),
        }
        .to_value()
        .expect("summary body"),
    );
    let projection = q.agreed(&[&named, &archive, &unaware, &summary]);

    assert!(matches!(projection.phase(), Phase::Archived { .. }));
    assert_eq!(
        status_of(&projection, &unaware),
        voided(VoidReason::Archived, Some(&archive))
    );
    assert_eq!(
        status_of(&projection, &summary),
        voided(VoidReason::Archived, Some(&archive))
    );
    assert!(projection.summaries().is_empty());
    let _ = joon;
}

#[test]
fn a_room_of_talk_alone_has_one_mediator_walk() {
    // Version 2 has no co-operators and no succession: the same mediator rule, one authority
    // holder, no second walk.
    let kira = signer(1);
    let genesis = super::authority_tests::genesis_at(&kira, 10, 2);
    let projection = fold(
        &set_of(&genesis, &[]),
        Profile::for_genesis(2).expect("version 2"),
    );
    assert_eq!(projection.mediator(), &kira.identity().peer_id);
    assert!(projection.summaries().is_empty());
}

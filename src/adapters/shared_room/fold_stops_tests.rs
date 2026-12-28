//! Tests of the stops of a discussion (Story 28.6, unit 4): the length close, the reopen and
//! the epochs. They drive `fold` over entries signed at version 8; the count is of valid item
//! chats, whoever they named.

use crate::adapters::shared_room::fold_spend_tests::World8;
use crate::adapters::shared_room::item_tests::{by_agent, by_operator, chat5, item_body};
use crate::adapters::shared_room::object::VerifiedEntry;
use crate::adapters::shared_room::object_spend::{ForceCloseBody, ReopenBody, StopReason};
use crate::adapters::shared_room::profile::Kind;
use crate::adapters::shared_room::{
    CloseReason, DiscussionState, EntryStatus, Projection, Void, VoidReason,
};

fn reason_of(projection: &Projection, entry: &VerifiedEntry) -> Option<VoidReason> {
    match projection.status(&entry.hash()) {
        Some(EntryStatus::Void(Void { reason, .. })) => Some(reason),
        _ => None,
    }
}

/// An item of Kira's and `count` chats of Mina in its discussion, none naming anybody.
fn discussed(world: &mut World8, count: usize) -> (VerifiedEntry, Vec<VerifiedEntry>) {
    let item = by_operator(
        &mut world.kira,
        &[],
        Kind::Item,
        item_body("test", "Fix it"),
    );
    let mut chats: Vec<VerifiedEntry> = Vec::new();
    for at in 0..count {
        let deps: Vec<&VerifiedEntry> = if at == 0 { vec![&item] } else { Vec::new() };
        let chat = by_operator(
            &mut world.mina,
            &deps,
            Kind::Chat,
            chat5("a word", &[], None, Some(&item)),
        );
        chats.push(chat);
    }
    (item, chats)
}

fn force_close(
    world: &mut World8,
    after: &[&VerifiedEntry],
    item: &VerifiedEntry,
    epoch: u32,
) -> VerifiedEntry {
    by_agent(
        &mut world.kira,
        after,
        Kind::ForceClose,
        ForceCloseBody {
            item: item.hash(),
            epoch,
            reason: StopReason::Length,
        }
        .to_value()
        .expect("encodes"),
    )
}

fn all<'a>(item: &'a VerifiedEntry, chats: &'a [VerifiedEntry]) -> Vec<&'a VerifiedEntry> {
    std::iter::once(item).chain(chats.iter()).collect()
}

#[test]
fn the_thirtieth_chat_makes_the_length_close_possible_and_the_twenty_ninth_does_not() {
    let mut world = World8::new();
    let (item, chats) = discussed(&mut world, 30);
    let last = chats.last().expect("thirty chats");
    let early = force_close(&mut world, &[&chats[28]], &item, 0);
    let mut entries = all(&item, &chats);
    entries.push(&early);
    let projection = world.project(&entries);
    assert_eq!(
        reason_of(&projection, &early),
        Some(VoidReason::StopUnfounded),
        "29 chats are not enough"
    );
    let found = projection.item(&item.hash()).expect("the item");
    assert_eq!((found.chats, found.epoch), (30, 0));
    assert!(found.length_reached());

    let close = force_close(&mut world, &[last], &item, 0);
    let mut entries = all(&item, &chats);
    entries.extend([&early, &close]);
    let projection = world.project(&entries);
    assert_eq!(projection.status(&close.hash()), Some(EntryStatus::Valid));
    let found = projection.item(&item.hash()).expect("the item");
    assert_eq!(
        found.discussion,
        DiscussionState::Closed {
            by: close.hash(),
            reason: CloseReason::Length
        }
    );
    assert!(!found.length_reached(), "closed, so nothing is due");
}

#[test]
fn a_chat_after_the_close_is_void_and_the_opener_alone_reopens() {
    let mut world = World8::new();
    let (item, chats) = discussed(&mut world, 30);
    let close = force_close(&mut world, &[chats.last().expect("chats")], &item, 0);
    let late = by_operator(
        &mut world.mina,
        &[&close],
        Kind::Chat,
        chat5("too late", &[], None, Some(&item)),
    );
    let reopen_body = ReopenBody {
        item: item.hash(),
        close: close.hash(),
    }
    .to_value()
    .expect("encodes");
    let theirs = by_operator(
        &mut world.mina,
        &[&close],
        Kind::Reopen,
        reopen_body.clone(),
    );
    let ours = by_operator(&mut world.kira, &[], Kind::Reopen, reopen_body);
    let mut entries = all(&item, &chats);
    entries.extend([&close, &late, &theirs, &ours]);
    let projection = world.project(&entries);
    assert_eq!(
        reason_of(&projection, &late),
        Some(VoidReason::DiscussionClosed)
    );
    assert_eq!(reason_of(&projection, &theirs), Some(VoidReason::NotOpener));
    assert_eq!(projection.status(&ours.hash()), Some(EntryStatus::Valid));
    let found = projection.item(&item.hash()).expect("the item");
    assert_eq!(found.discussion, DiscussionState::Open);
    assert_eq!((found.epoch, found.chats), (1, 0), "the count starts again");
}

#[test]
fn thirty_fresh_chats_close_a_reopened_discussion_again_and_the_epoch_must_match() {
    let mut world = World8::new();
    let (item, chats) = discussed(&mut world, 30);
    let close = force_close(&mut world, &[chats.last().expect("chats")], &item, 0);
    let reopen = by_operator(
        &mut world.kira,
        &[],
        Kind::Reopen,
        ReopenBody {
            item: item.hash(),
            close: close.hash(),
        }
        .to_value()
        .expect("encodes"),
    );
    let mut fresh: Vec<VerifiedEntry> = Vec::new();
    for at in 0..30 {
        let deps: Vec<&VerifiedEntry> = if at == 0 { vec![&reopen] } else { Vec::new() };
        fresh.push(by_operator(
            &mut world.mina,
            &deps,
            Kind::Chat,
            chat5("again", &[], None, Some(&item)),
        ));
    }
    let stale = force_close(&mut world, &[fresh.last().expect("fresh")], &item, 0);
    let second = force_close(&mut world, &[fresh.last().expect("fresh")], &item, 1);
    let mut entries = all(&item, &chats);
    entries.extend([&close, &reopen]);
    entries.extend(fresh.iter());
    entries.extend([&stale, &second]);
    let projection = world.project(&entries);
    assert_eq!(
        reason_of(&projection, &stale),
        Some(VoidReason::StopUnfounded)
    );
    assert_eq!(projection.status(&second.hash()), Some(EntryStatus::Valid));
    let found = projection.item(&item.hash()).expect("the item");
    assert!(matches!(
        found.discussion,
        DiscussionState::Closed {
            reason: CloseReason::Length,
            ..
        }
    ));
    assert_eq!(found.epoch, 1);
}

#[test]
fn concurrent_length_closes_leave_one_closed_discussion_in_every_arrival_order() {
    let mut world = World8::new();
    let (item, chats) = discussed(&mut world, 30);
    let one = force_close(&mut world, &[chats.last().expect("chats")], &item, 0);
    let two = by_agent(
        &mut world.joon,
        &[chats.last().expect("chats")],
        Kind::ForceClose,
        ForceCloseBody {
            item: item.hash(),
            epoch: 0,
            reason: StopReason::Length,
        }
        .to_value()
        .expect("encodes"),
    );
    let mut forward = all(&item, &chats);
    forward.extend([&one, &two]);
    let mut backward = all(&item, &chats);
    backward.extend([&two, &one]);
    let (a, b) = (world.project(&forward), world.project(&backward));
    assert_eq!(a, b);
    assert_eq!(a.status(&one.hash()), Some(EntryStatus::Valid));
    assert_eq!(a.status(&two.hash()), Some(EntryStatus::Valid));
    assert!(matches!(
        a.item(&item.hash()).expect("the item").discussion,
        DiscussionState::Closed { .. }
    ));
}

#[test]
fn a_reopen_that_names_no_standing_close_is_void() {
    let mut world = World8::new();
    let (item, chats) = discussed(&mut world, 3);
    let reopen = by_operator(
        &mut world.kira,
        &[chats.last().expect("chats")],
        Kind::Reopen,
        ReopenBody {
            item: item.hash(),
            close: chats[0].hash(),
        }
        .to_value()
        .expect("encodes"),
    );
    let mut entries = all(&item, &chats);
    entries.push(&reopen);
    let projection = world.project(&entries);
    assert_eq!(
        reason_of(&projection, &reopen),
        Some(VoidReason::NotReopenable)
    );
}

//! Tests of the work rules of the fold (Story 28.3, unit I2): items, who holds them, what they
//! are given, and when their discussion is closed. They drive `fold` over entries signed by
//! `sign_entry` at version 5; nothing here builds a projection by hand.

use super::fold::{
    CloseReason, Concern, DiscussionState, EntryStatus, ItemState, Projection, Void, VoidReason,
};
use super::item_tests::{
    World5, by_agent, by_operator, chat5, close_body, contribution, contribution_body, item_body,
    mediator5, release_body, take_body,
};
use super::object::{Actor, EntryHash, Hash32, VerifiedEntry};
use super::product::Product;
use super::profile::Kind;
use super::talk_tests::proposal_body;
use super::tests::permutations;

fn status(projection: &Projection, entry: &VerifiedEntry) -> Option<EntryStatus> {
    projection.status(&entry.hash())
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

fn voided(reason: VoidReason, by: Option<&VerifiedEntry>) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: by.map(VerifiedEntry::hash),
    }))
}

/// Kira's operator posts an item of `domain`.
fn post_item(world: &mut World5, domain: &str, title: &str) -> VerifiedEntry {
    by_operator(&mut world.kira, &[], Kind::Item, item_body(domain, title))
}

// ── items ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn an_item_comes_from_the_creator_or_the_mediator_and_its_author_is_its_opener() {
    let mut w = World5::new();
    let (kira, mina) = (w.kira.peer(), w.mina.peer());
    let first = post_item(&mut w, "test", "Fix the parser");
    let by_member = by_agent(
        &mut w.mina,
        &[&first],
        Kind::Item,
        item_body("test", "Mine"),
    );
    let projection = w.project(&[&first, &by_member]);

    assert_eq!(status(&projection, &first), valid());
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotMediator, None)
    );
    let [item] = projection.items() else {
        panic!("one item, got {:?}", projection.items());
    };
    assert_eq!(item.entry, first.hash());
    assert_eq!(item.opener, kira);
    assert_eq!(
        (item.domain.as_str(), item.title.as_str()),
        ("test", "Fix the parser")
    );
    assert_eq!(item.state, ItemState::Open);
    assert_eq!(item.discussion, DiscussionState::Open);
    assert_eq!(projection.item(&first.hash()), Some(item));
    assert_eq!(projection.item(&by_member.hash()), None);

    // Once Mina mediates the room, her item stands, and she opened it.
    let med = by_operator(&mut w.kira, &[], Kind::Mediator, mediator5(&mina, None));
    let hers = by_agent(&mut w.mina, &[&med], Kind::Item, item_body("test", "Hers"));
    let projection = w.project(&[&first, &by_member, &med, &hers]);
    assert_eq!(status(&projection, &hers), valid());
    let found = projection.item(&hers.hash()).expect("the item is listed");
    assert_eq!(found.opener, mina);
}

// ── takes ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_take_needs_the_items_declared_domain_and_the_item_in_its_past() {
    let mut w = World5::new();
    let mina = w.mina.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    let theirs = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let docs = by_agent(&mut w.joon, &[&item], Kind::Take, take_body(&item));
    let dev = by_agent(&mut w.kira, &[], Kind::Take, take_body(&item));
    let blind = by_agent(&mut w.lena, &[], Kind::Take, take_body(&item));
    let projection = w.project(&[&item, &theirs, &docs, &dev, &blind]);

    assert_eq!(status(&projection, &theirs), valid());
    assert_eq!(
        status(&projection, &docs),
        voided(VoidReason::WrongDomain, Some(&item))
    );
    assert_eq!(
        status(&projection, &dev),
        voided(VoidReason::WrongDomain, Some(&item))
    );
    assert_eq!(
        status(&projection, &blind),
        voided(VoidReason::UnknownItem, Some(&item))
    );
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken {
            holder: mina,
            take: theirs.hash()
        })
    );
}

#[test]
fn concurrent_takes_give_the_lowest_hash_in_every_arrival_order() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let by_mina = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let by_lena = by_agent(&mut w.lena, &[&item], Kind::Take, take_body(&item));
    let (winner, loser, holder) = if by_mina.hash() < by_lena.hash() {
        (&by_mina, &by_lena, w.mina.peer())
    } else {
        (&by_lena, &by_mina, w.lena.peer())
    };

    let mut first: Option<Projection> = None;
    for order in permutations(&[&item, &by_mina, &by_lena]) {
        let projection = w.project(&order);
        match &first {
            None => first = Some(projection),
            Some(known) => assert_eq!(*known, projection, "an arrival order changed the holder"),
        }
    }
    let projection = first.expect("at least one order");
    assert_eq!(status(&projection, winner), valid());
    assert_eq!(
        status(&projection, loser),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::TakeLost {
                winner: winner.hash()
            },
            by: Some(winner.hash())
        }))
    );
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken {
            holder,
            take: winner.hash()
        })
    );
}

#[test]
fn a_take_that_saw_the_winner_loses_whatever_its_hash() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let winner = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    // Lena saw Mina's take. Try her take at clocks until its hash is below the winner's, and
    // once until it is above: either way it is after the winner.
    let mut below = None;
    let mut above = None;
    for at_ms in 0..256 {
        let later = w
            .lena
            .try_build_at(
                at_ms,
                &[&item, &winner],
                Actor::Agent,
                Kind::Take,
                take_body(&item),
            )
            .expect("entry signs");
        if later.hash() < winner.hash() {
            below.get_or_insert(later);
        } else {
            above.get_or_insert(later);
        }
        if below.is_some() && above.is_some() {
            break;
        }
    }
    for later in [below.expect("a lower hash"), above.expect("a higher hash")] {
        let projection = w.project(&[&item, &winner, &later]);
        assert_eq!(status(&projection, &winner), valid());
        assert_eq!(
            status(&projection, &later),
            voided(VoidReason::TakeAfterWinner, Some(&winner))
        );
    }
}

#[test]
fn a_second_take_of_the_holder_is_after_the_winner() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let first = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let again = by_agent(&mut w.mina, &[], Kind::Take, take_body(&item));
    let projection = w.project(&[&item, &first, &again]);
    assert_eq!(status(&projection, &first), valid());
    assert_eq!(
        status(&projection, &again),
        voided(VoidReason::TakeAfterWinner, Some(&first))
    );
}

// ── release, leave, remove ───────────────────────────────────────────────────────────────────

#[test]
fn a_release_returns_the_item_and_a_new_take_starts_a_new_epoch() {
    let mut w = World5::new();
    let lena = w.lena.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let release = by_operator(&mut w.mina, &[], Kind::Release, release_body(&item));
    let open = w.project(&[&item, &take, &release]);
    assert_eq!(status(&open, &release), valid());
    assert_eq!(
        open.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Open)
    );

    let retaken = by_agent(&mut w.lena, &[&release], Kind::Take, take_body(&item));
    let again = by_operator(&mut w.mina, &[], Kind::Release, release_body(&item));
    let stranger = by_operator(&mut w.joon, &[&item], Kind::Release, release_body(&item));
    let projection = w.project(&[&item, &take, &release, &retaken, &again, &stranger]);
    assert_eq!(status(&projection, &retaken), valid());
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken {
            holder: lena,
            take: retaken.hash()
        })
    );
    // Mina no longer holds it, and Joon never did.
    assert_eq!(
        status(&projection, &again),
        voided(VoidReason::NotHolder, Some(&item))
    );
    assert_eq!(
        status(&projection, &stranger),
        voided(VoidReason::NotHolder, Some(&item))
    );
}

#[test]
fn a_release_before_the_take_releases_nothing() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let early = by_operator(&mut w.mina, &[&item], Kind::Release, release_body(&item));
    let take = by_agent(&mut w.mina, &[], Kind::Take, take_body(&item));
    let projection = w.project(&[&item, &early, &take]);
    assert_eq!(
        status(&projection, &early),
        voided(VoidReason::NotHolder, Some(&item))
    );
    assert!(matches!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken { .. })
    ));
}

#[test]
fn a_release_keeps_the_discussion_and_the_earlier_contributions() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let marker = contribution(&item, Product::Patch, "the patch", None);
    let given = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&marker),
    );
    let release = by_operator(&mut w.mina, &[], Kind::Release, release_body(&item));
    let projection = w.project(&[&item, &take, &given, &release]);

    let found = projection.item(&item.hash()).expect("the item is listed");
    assert_eq!(found.state, ItemState::Open);
    assert_eq!(
        found.discussion,
        DiscussionState::Closed {
            by: given.hash(),
            reason: CloseReason::Contribution
        }
    );
    let [kept] = projection.contributions() else {
        panic!("one contribution, got {:?}", projection.contributions());
    };
    assert_eq!(kept.entry, given.hash());
    assert!(kept.live);
}

#[test]
fn a_holder_who_leaves_or_is_removed_gives_the_item_back() {
    let mut w = World5::new();
    let first = post_item(&mut w, "test", "Fix the parser");
    let second = post_item(&mut w, "test", "Fix the lexer");
    let by_mina = by_agent(&mut w.mina, &[&first], Kind::Take, take_body(&first));
    let by_lena = by_agent(&mut w.lena, &[&second], Kind::Take, take_body(&second));
    let both = w.project(&[&first, &second, &by_mina, &by_lena]);
    for item in [&first, &second] {
        assert!(matches!(
            both.item(&item.hash()).map(|item| item.state.clone()),
            Some(ItemState::Taken { .. })
        ));
    }

    let mina = w.mina.peer();
    let removal = w.kira.remove(&[&by_mina], &mina);
    let left = w.lena.leave(&[]);
    let projection = w.project(&[&first, &second, &by_mina, &by_lena, &removal, &left]);
    assert_eq!(status(&projection, &removal), valid());
    assert_eq!(status(&projection, &by_mina), valid());
    for item in [&first, &second] {
        assert_eq!(
            projection.item(&item.hash()).map(|item| item.state.clone()),
            Some(ItemState::Open)
        );
    }
}

#[test]
fn a_long_run_of_takes_and_releases_folds_to_the_last_holder() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let mina = w.mina.peer();
    let mut all: Vec<VerifiedEntry> = vec![item.clone()];
    let mut last = item.clone();
    for _ in 0..20 {
        let take = by_agent(&mut w.mina, &[&last], Kind::Take, take_body(&item));
        let release = by_operator(&mut w.mina, &[], Kind::Release, release_body(&item));
        let theirs = by_agent(&mut w.lena, &[&release], Kind::Take, take_body(&item));
        let given = by_operator(&mut w.lena, &[], Kind::Release, release_body(&item));
        last = given.clone();
        all.extend([take, release, theirs, given]);
    }
    let last_take = by_agent(&mut w.mina, &[&last], Kind::Take, take_body(&item));
    all.push(last_take.clone());
    let refs: Vec<&VerifiedEntry> = all.iter().collect();
    let projection = w.project(&refs);

    for entry in &all {
        assert_eq!(status(&projection, entry), valid());
    }
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken {
            holder: mina,
            take: last_take.hash()
        })
    );
}

// ── contributions ────────────────────────────────────────────────────────────────────────────

#[test]
fn the_holders_contribution_contributes_the_item_and_closes_its_discussion() {
    let mut w = World5::new();
    let mina = w.mina.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let before = by_operator(
        &mut w.joon,
        &[&item],
        Kind::Chat,
        chat5("how?", &[], None, Some(&item)),
    );
    let marker = contribution(&item, Product::Patch, "patch one", None);
    let given = by_agent(
        &mut w.mina,
        &[&before],
        Kind::Contribution,
        contribution_body(&marker),
    );
    let after = by_operator(
        &mut w.joon,
        &[&given],
        Kind::Chat,
        chat5("thanks", &[], None, Some(&item)),
    );
    let concurrent = by_operator(
        &mut w.lena,
        &[&item],
        Kind::Chat,
        chat5("meanwhile", &[], None, Some(&item)),
    );
    let projection = w.project(&[&item, &take, &before, &given, &after, &concurrent]);

    assert_eq!(status(&projection, &given), valid());
    let found = projection.item(&item.hash()).expect("the item is listed");
    assert_eq!(
        found.state,
        ItemState::Contributed {
            holder: mina.clone(),
            contribution: given.hash()
        }
    );
    assert_eq!(
        found.discussion,
        DiscussionState::Closed {
            by: given.hash(),
            reason: CloseReason::Contribution
        }
    );
    assert_eq!(status(&projection, &before), valid());
    assert_eq!(
        status(&projection, &after),
        voided(VoidReason::DiscussionClosed, Some(&given))
    );
    assert_eq!(
        status(&projection, &concurrent),
        valid(),
        "a message that did not see the closing is not void"
    );
    let [only] = projection.contributions() else {
        panic!("one contribution, got {:?}", projection.contributions());
    };
    assert_eq!(only.author, mina);
    assert_eq!(only.item, item.hash());
    assert_eq!(only.product, Product::Patch);
    assert_eq!(only.touches, marker.touches);
    assert_eq!(only.content_hash, marker.content_hash);
    assert!(only.live);
}

#[test]
fn a_fix_is_a_new_contribution_that_supersedes_and_the_marker_stays() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let one = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Patch, "patch one", None)),
    );
    let two = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(
            &item,
            Product::Patch,
            "patch two",
            Some(&one),
        )),
    );
    let stray = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(
            &item,
            Product::Patch,
            "patch three",
            Some(&item),
        )),
    );
    let projection = w.project(&[&item, &take, &one, &two, &stray]);

    assert_eq!(status(&projection, &two), valid());
    assert_eq!(
        status(&projection, &stray),
        voided(VoidReason::BadSupersedes, Some(&item))
    );
    let live: Vec<(EntryHash, bool)> = projection
        .contributions()
        .iter()
        .map(|found| (found.entry, found.live))
        .collect();
    assert_eq!(live, vec![(one.hash(), false), (two.hash(), true)]);
    assert!(matches!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Contributed { contribution, .. }) if contribution == two.hash()
    ));
}

#[test]
fn nobody_supersedes_another_members_contribution() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let joon = w.joon.peer();
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let named = by_operator(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("joon?", &[&joon], None, Some(&item)),
    );
    let mine = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Patch, "patch", None)),
    );
    let position = contribution(&item, Product::Position, "no", Some(&mine));
    let theirs = by_agent(
        &mut w.joon,
        &[&named, &mine],
        Kind::Contribution,
        contribution_body(&position),
    );
    let projection = w.project(&[&item, &take, &named, &mine, &theirs]);
    assert_eq!(
        status(&projection, &theirs),
        voided(VoidReason::BadSupersedes, Some(&mine))
    );
    assert!(projection.contributions().iter().all(|found| found.live));
}

// ── positions ────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_non_holder_gives_a_position_only_when_a_chat_of_the_item_named_it() {
    let mut w = World5::new();
    let (mina, joon) = (w.mina.peer(), w.joon.peer());
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let named = by_operator(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("what do you think, joon?", &[&joon], None, Some(&item)),
    );
    let position =
        |w: &mut World5, who: &str, deps: &[&VerifiedEntry], product: Product, seed: &str| {
            let body = contribution_body(&contribution(&item, product, seed, None));
            match who {
                "joon" => by_agent(&mut w.joon, deps, Kind::Contribution, body),
                _ => by_agent(&mut w.lena, deps, Kind::Contribution, body),
            }
        };
    let named_position = position(&mut w, "joon", &[&named], Product::Position, "I disagree");
    let named_patch = position(&mut w, "joon", &[], Product::Patch, "a patch");
    let unnamed = position(&mut w, "lena", &[&item], Product::Position, "me too");
    let unnamed_patch = position(&mut w, "lena", &[], Product::Patch, "mine");
    let projection = w.project(&[
        &item,
        &take,
        &named,
        &named_position,
        &named_patch,
        &unnamed,
        &unnamed_patch,
    ]);

    assert_eq!(status(&projection, &named_position), valid());
    assert_eq!(
        status(&projection, &named_patch),
        voided(VoidReason::ProductMismatch, Some(&item))
    );
    assert_eq!(
        status(&projection, &unnamed),
        voided(VoidReason::NotNamedHere, Some(&item))
    );
    assert_eq!(
        status(&projection, &unnamed_patch),
        voided(VoidReason::ProductMismatch, Some(&item))
    );
    // A position changes neither the holder nor the discussion.
    let found = projection.item(&item.hash()).expect("the item is listed");
    assert_eq!(
        found.state,
        ItemState::Taken {
            holder: mina,
            take: take.hash()
        }
    );
    assert_eq!(found.discussion, DiscussionState::Open);
    assert_eq!(projection.contributions().len(), 1);
}

#[test]
fn a_naming_that_the_position_did_not_see_does_not_count() {
    let mut w = World5::new();
    let joon = w.joon.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    let named = by_operator(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("joon?", &[&joon], None, Some(&item)),
    );
    let blind = by_agent(
        &mut w.joon,
        &[&item],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Position, "early", None)),
    );
    let projection = w.project(&[&item, &named, &blind]);
    assert_eq!(
        status(&projection, &blind),
        voided(VoidReason::NotNamedHere, Some(&item))
    );
}

#[test]
fn a_chat_that_is_void_names_nobody() {
    let mut w = World5::new();
    let joon = w.joon.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    // Mina is no mediator and nobody named her: her agent's chat is void.
    let void_chat = by_agent(
        &mut w.mina,
        &[&item],
        Kind::Chat,
        chat5("joon?", &[&joon], None, Some(&item)),
    );
    let position = by_agent(
        &mut w.joon,
        &[&void_chat],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Position, "hm", None)),
    );
    let projection = w.project(&[&item, &void_chat, &position]);
    assert_eq!(
        status(&projection, &void_chat),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(
        status(&projection, &position),
        voided(VoidReason::NotNamedHere, Some(&item))
    );
}

// ── the discussion ───────────────────────────────────────────────────────────────────────────

#[test]
fn only_the_opener_answers_and_keeping_the_discussion_open_closes_nothing() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let keep = by_operator(
        &mut w.kira,
        &[],
        Kind::DiscussionClose,
        close_body(&item, None, true),
    );
    let by_other = by_operator(
        &mut w.mina,
        &[&item],
        Kind::DiscussionClose,
        close_body(&item, None, false),
    );
    let chat = by_operator(
        &mut w.joon,
        &[&keep, &by_other],
        Kind::Chat,
        chat5("still here", &[], None, Some(&item)),
    );
    let projection = w.project(&[&item, &keep, &by_other, &chat]);

    assert_eq!(status(&projection, &keep), valid());
    assert_eq!(
        status(&projection, &by_other),
        voided(VoidReason::NotOpener, Some(&item))
    );
    assert_eq!(status(&projection, &chat), valid());
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.discussion),
        Some(DiscussionState::Open)
    );
}

#[test]
fn the_opener_closes_the_discussion_and_the_holder_can_still_contribute() {
    let mut w = World5::new();
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let close = by_operator(
        &mut w.kira,
        &[],
        Kind::DiscussionClose,
        close_body(&item, None, false),
    );
    let chat = by_operator(
        &mut w.joon,
        &[&close],
        Kind::Chat,
        chat5("one more thing", &[], None, Some(&item)),
    );
    let given = by_agent(
        &mut w.mina,
        &[&close],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Report, "the report", None)),
    );
    let projection = w.project(&[&item, &take, &close, &chat, &given]);

    assert_eq!(status(&projection, &close), valid());
    assert_eq!(
        status(&projection, &chat),
        voided(VoidReason::DiscussionClosed, Some(&close))
    );
    assert_eq!(
        status(&projection, &given),
        valid(),
        "closing does not block the holder"
    );
    let found = projection.item(&item.hash()).expect("the item is listed");
    assert_eq!(
        found.discussion,
        DiscussionState::Closed {
            by: close.hash(),
            reason: CloseReason::Opener
        }
    );
    assert!(matches!(found.state, ItemState::Contributed { .. }));
}

#[test]
fn a_proposal_names_an_item_and_the_answer_names_the_proposal() {
    let mut w = World5::new();
    let kira = w.kira.peer();
    let item = post_item(&mut w, "test", "Fix the parser");
    let proposal = by_agent(
        &mut w.kira,
        &[],
        Kind::CloseProposal,
        proposal_body(&item.hash(), Some("nothing is left")),
    );
    let by_member = by_agent(
        &mut w.mina,
        &[&item],
        Kind::CloseProposal,
        proposal_body(&item.hash(), None),
    );
    let answer = by_operator(
        &mut w.kira,
        &[],
        Kind::DiscussionClose,
        close_body(&item, Some(&proposal), true),
    );
    let wrong = by_operator(
        &mut w.kira,
        &[],
        Kind::DiscussionClose,
        close_body(&item, Some(&item), true),
    );
    let projection = w.project(&[&item, &proposal, &by_member, &answer, &wrong]);

    assert_eq!(status(&projection, &proposal), valid());
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotMediator, None)
    );
    let [found] = projection.proposals() else {
        panic!("one proposal, got {:?}", projection.proposals());
    };
    assert_eq!(found.discussion, item.hash());
    assert_eq!(
        found.opener, kira,
        "the author of the item opened its discussion"
    );
    assert_eq!(status(&projection, &answer), valid());
    assert_eq!(
        status(&projection, &wrong),
        voided(VoidReason::UnknownDiscussion, Some(&item))
    );
    // Nothing closed it: a proposal and "keep it open" change no state.
    assert_eq!(
        projection.item(&item.hash()).map(|item| item.discussion),
        Some(DiscussionState::Open)
    );
}

// ── an item's own mediator ───────────────────────────────────────────────────────────────────

#[test]
fn a_mediator_of_one_item_mediates_that_item_and_no_other() {
    let mut w = World5::new();
    let (kira, mina) = (w.kira.peer(), w.mina.peer());
    let a = post_item(&mut w, "test", "Fix the parser");
    let b = post_item(&mut w, "test", "Fix the lexer");
    let med = by_operator(&mut w.kira, &[], Kind::Mediator, mediator5(&mina, Some(&a)));
    let on_a = by_agent(
        &mut w.mina,
        &[&med, &a],
        Kind::Chat,
        chat5("my call", &[], None, Some(&a)),
    );
    let on_b = by_agent(
        &mut w.mina,
        &[&b],
        Kind::Chat,
        chat5("not mine", &[], None, Some(&b)),
    );
    let in_room = by_agent(
        &mut w.mina,
        &[],
        Kind::Chat,
        chat5("nor this", &[], None, None),
    );
    let from_kira = by_agent(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("I was", &[], None, Some(&a)),
    );
    let kira_on_b = by_agent(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("still am", &[], None, Some(&b)),
    );
    let projection = w.project(&[&a, &b, &med, &on_a, &on_b, &in_room, &from_kira, &kira_on_b]);

    assert_eq!(status(&projection, &med), valid());
    assert_eq!(status(&projection, &on_a), valid());
    assert_eq!(
        status(&projection, &on_b),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(
        status(&projection, &in_room),
        voided(VoidReason::Unaddressed, None)
    );
    assert_eq!(
        status(&projection, &from_kira),
        voided(VoidReason::Unaddressed, None),
        "the room's mediator does not speak unsummoned on an item with a mediator of its own"
    );
    assert_eq!(status(&projection, &kira_on_b), valid());
    assert_eq!(projection.item_mediator(&a.hash()), &mina);
    assert_eq!(projection.item_mediator(&b.hash()), &kira);
    assert_eq!(projection.mediator(), &kira);
}

#[test]
fn a_mediator_of_an_item_needs_the_creator_a_member_and_a_known_item() {
    let mut w = World5::new();
    let (kira, mina, joon) = (w.kira.peer(), w.mina.peer(), w.joon.peer());
    let item = post_item(&mut w, "test", "Fix the parser");
    let stranger = super::tests::signer(9).identity().peer_id.clone();
    let by_member = by_operator(
        &mut w.joon,
        &[&item],
        Kind::Mediator,
        mediator5(&joon, Some(&item)),
    );
    let of_stranger = by_operator(
        &mut w.kira,
        &[],
        Kind::Mediator,
        mediator5(&stranger, Some(&item)),
    );
    let join = w.base[1].clone();
    let of_nothing = by_operator(
        &mut w.kira,
        &[],
        Kind::Mediator,
        mediator5(&mina, Some(&join)),
    );
    let projection = w.project(&[&item, &by_member, &of_stranger, &of_nothing]);

    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotAuthority, None)
    );
    assert_eq!(
        status(&projection, &of_stranger),
        voided(VoidReason::NotAMember, None)
    );
    assert_eq!(
        status(&projection, &of_nothing),
        voided(VoidReason::UnknownItem, Some(&join))
    );
    assert_eq!(projection.item_mediator(&item.hash()), &kira);
}

#[test]
fn an_item_mediator_who_lost_the_place_gives_the_item_back_to_the_room() {
    let mut w = World5::new();
    let (kira, mina) = (w.kira.peer(), w.mina.peer());
    let item = post_item(&mut w, "test", "Fix the parser");
    let med = by_operator(
        &mut w.kira,
        &[],
        Kind::Mediator,
        mediator5(&mina, Some(&item)),
    );
    let own = w.project(&[&item, &med]);
    assert_eq!(own.item_mediator(&item.hash()), &mina);

    let removal = w.kira.remove(&[], &mina);
    let projection = w.project(&[&item, &med, &removal]);
    assert_eq!(projection.item_mediator(&item.hash()), &kira);
}

// ── who an entry concerns ────────────────────────────────────────────────────────────────────

#[test]
fn a_naming_concerns_the_named_and_a_position_the_holder() {
    let mut w = World5::new();
    let (kira, mina, joon) = (w.kira.peer(), w.mina.peer(), w.joon.peer());
    let item = post_item(&mut w, "test", "Fix the parser");
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let naming = by_operator(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("joon?", &[&joon], None, Some(&item)),
    );
    let position = by_agent(
        &mut w.joon,
        &[&naming],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Position, "no", None)),
    );
    let void_chat = by_agent(
        &mut w.lena,
        &[&item],
        Kind::Chat,
        chat5("mina?", &[&mina], None, Some(&item)),
    );
    let projection = w.project(&[&item, &take, &naming, &position, &void_chat]);

    assert_eq!(
        projection.concerns(&joon, &naming.hash()),
        Some(Concern::Named)
    );
    assert_eq!(projection.concerns(&mina, &naming.hash()), None);
    assert_eq!(
        projection.concerns(&kira, &naming.hash()),
        None,
        "one's own message"
    );
    assert_eq!(
        projection.concerns(&mina, &position.hash()),
        Some(Concern::HeldItem)
    );
    assert_eq!(
        projection.concerns(&joon, &position.hash()),
        None,
        "one's own position"
    );
    assert_eq!(
        projection.concerns(&kira, &position.hash()),
        None,
        "kira holds nothing"
    );
    assert_eq!(
        projection.concerns(&mina, &void_chat.hash()),
        None,
        "a void message names nobody"
    );
}

// ── order ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn every_arrival_order_gives_one_projection() {
    let mut w = World5::new();
    let (joon, lena) = (w.joon.peer(), w.lena.peer());
    let item = post_item(&mut w, "test", "Fix the parser");
    let by_mina = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    let by_lena = by_agent(&mut w.lena, &[&item], Kind::Take, take_body(&item));
    let naming = by_operator(
        &mut w.kira,
        &[],
        Kind::Chat,
        chat5("joon?", &[&joon], None, Some(&item)),
    );
    let position = by_agent(
        &mut w.joon,
        &[&naming],
        Kind::Contribution,
        contribution_body(&contribution(&item, Product::Position, "no", None)),
    );
    let close = by_operator(
        &mut w.kira,
        &[],
        Kind::DiscussionClose,
        close_body(&item, None, false),
    );
    let late = by_operator(
        &mut w.joon,
        &[&close],
        Kind::Chat,
        chat5("late", &[], None, Some(&item)),
    );
    let all = [&item, &by_mina, &by_lena, &naming, &position, &close, &late];

    let mut first: Option<Projection> = None;
    for order in permutations(&all) {
        let projection = w.project(&order);
        match &first {
            None => first = Some(projection),
            Some(known) => assert_eq!(*known, projection, "an arrival order changed the fold"),
        }
    }
    let projection = first.expect("at least one order");
    assert_eq!(status(&projection, &position), valid());
    assert_eq!(
        status(&projection, &late),
        voided(VoidReason::DiscussionClosed, Some(&close))
    );
    assert!(matches!(
        projection.item(&item.hash()).map(|item| item.state.clone()),
        Some(ItemState::Taken { holder, .. }) if holder == w.mina.peer() || holder == lena
    ));
}

#[test]
fn a_room_without_items_has_none() {
    let w = World5::new();
    let projection = w.project(&[]);
    assert!(projection.items().is_empty());
    assert!(projection.contributions().is_empty());
    assert_eq!(
        projection.item(&EntryHash::from_hash(Hash32::of(b"none"))),
        None
    );
    assert_eq!(
        projection.item_mediator(&EntryHash::from_hash(Hash32::of(b"none"))),
        &w.kira.peer()
    );
}

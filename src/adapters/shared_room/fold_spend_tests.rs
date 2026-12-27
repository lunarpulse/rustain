//! Tests of the spend rules of the fold (Story 28.6, unit 1): what each feed reported, what the
//! room adds up to (lower bounds, unknown never zero), the own limits and their attestations,
//! and the wake holds. They drive `fold` over entries signed at version 8.

use super::authority_tests::Feed;
use super::fold::{EntryStatus, Projection, VerifiedSet, Void, VoidReason, fold};
use super::item_tests::{by_agent, by_operator, chat5};
use super::object::{
    Actor, Budget, GenesisBody, MemberDescriptor, UnsignedAcceptance, UnsignedEntry, VerifiedEntry,
    sign_acceptance, sign_entry, verify_entry,
};
use super::object_spend::{
    Dimension, HoldBody, HoldReleaseBody, LimitBody, LimitReachedBody, SpendBody,
};
use super::profile::{Kind, Profile};
use super::tests::{invite_body, join_body, signer, tokens};
use crate::adapters::rap::AgentSigner;

const V8: u16 = 8;

fn descriptor(operator: &str, domain: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: domain.to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2, 3, 4, 5, 6, 7, 8],
    }
}

/// A room of version 8 with a budget of 100 000 tokens. Kira creates it; Mina and Joon join.
pub(super) struct World8 {
    pub genesis: VerifiedEntry,
    pub kira: Feed,
    pub mina: Feed,
    pub joon: Feed,
    pub base: Vec<VerifiedEntry>,
}

impl World8 {
    pub(super) fn new() -> Self {
        let creator = signer(1);
        let body = GenesisBody {
            name: "Spend room".to_owned(),
            topic: "keep count".to_owned(),
            budget: tokens(100_000),
            creator: descriptor("Kira", "dev"),
        };
        let signed = sign_entry(
            &creator,
            UnsignedEntry {
                v: V8,
                room: None,
                author: creator.identity().peer_id.clone(),
                membership: None,
                seq: 0,
                prev: None,
                deps: Vec::new(),
                actor: Actor::Operator,
                at_ms: 10,
                kind: Kind::Genesis,
                body: body.to_value().expect("genesis body encodes"),
            },
        )
        .expect("genesis signs");
        let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
        let terms = body.terms();
        let mut kira = Feed::creator(creator, &genesis);
        let mut base = Vec::new();
        let mut admit = |who: AgentSigner, operator: &str, domain: &str| {
            let invite = kira.push(&[], Kind::Invite, invite_body(&who, &terms));
            let accepted = sign_acceptance(
                &who,
                V8,
                UnsignedAcceptance {
                    invite: invite.hash(),
                    terms_digest: terms.digest(),
                    descriptor: descriptor(operator, domain),
                },
            )
            .expect("acceptance signs");
            let join = kira.push(&[], Kind::Join, join_body(&accepted));
            let feed = Feed::member(who, &join);
            base.extend([invite, join]);
            feed
        };
        let mina = admit(signer(2), "Mina", "test");
        let joon = admit(signer(3), "Joon", "docs");
        Self {
            genesis,
            kira,
            mina,
            joon,
            base,
        }
    }

    pub(super) fn project(&self, entries: &[&VerifiedEntry]) -> Projection {
        let profile = Profile::for_genesis(V8).expect("version 8 is served");
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        fold(&set, profile)
    }
}

pub(super) fn spend(feed: &mut Feed, tokens: u64, cost_micros: Option<u64>) -> VerifiedEntry {
    by_agent(
        feed,
        &[],
        Kind::Spend,
        SpendBody {
            tokens,
            cost_micros,
        }
        .to_value()
        .expect("encodes"),
    )
}

fn limit_reached(feed: &mut Feed, dimension: Dimension) -> VerifiedEntry {
    by_agent(
        feed,
        &[],
        Kind::LimitReached,
        LimitReachedBody { dimension }.to_value().expect("encodes"),
    )
}

fn voided(projection: &Projection, entry: &VerifiedEntry) -> Option<VoidReason> {
    match projection.status(&entry.hash()) {
        Some(EntryStatus::Void(Void { reason, .. })) => Some(reason),
        _ => None,
    }
}

#[test]
fn each_feed_counts_its_latest_report_and_a_feed_that_never_reported_is_unknown() {
    let mut world = World8::new();
    let first = spend(&mut world.mina, 400, Some(400_000));
    let second = spend(&mut world.mina, 740, Some(740_000));
    let kira = spend(&mut world.kira, 840, Some(840_000));
    let projection = world.project(&[&first, &second, &kira]);
    let totals = projection.room_spend().totals();
    assert_eq!(totals.tokens, 1_580, "the latest of Mina's feed, not both");
    assert_eq!(totals.cost_micros, 1_580_000);
    assert_eq!(projection.room_spend().silent(), 1, "Joon said nothing");
    assert!(totals.tokens_unknown && totals.cost_unknown, "not zero");
    assert_eq!(voided(&projection, &first), None);
}

#[test]
fn an_unknown_cost_leaves_the_tokens_known_and_the_money_unknown() {
    let mut world = World8::new();
    let kira = spend(&mut world.kira, 10, Some(300));
    let mina = spend(&mut world.mina, 20, None);
    let joon = spend(&mut world.joon, 30, Some(500));
    let totals = world.project(&[&kira, &mina, &joon]).room_spend().totals();
    assert_eq!((totals.tokens, totals.tokens_unknown), (60, false));
    assert_eq!((totals.cost_micros, totals.cost_unknown), (800, true));
}

#[test]
fn a_report_cannot_shrink_a_known_figure_or_turn_an_unknown_cost_known() {
    let mut world = World8::new();
    let high = spend(&mut world.mina, 500, Some(900));
    let smaller = spend(&mut world.mina, 400, Some(900));
    let cheaper = spend(&mut world.mina, 500, Some(100));
    let unknown = spend(&mut world.mina, 600, None);
    let forgiven = spend(&mut world.mina, 700, Some(2_000));
    let projection = world.project(&[&high, &smaller, &cheaper, &unknown, &forgiven]);
    assert_eq!(
        voided(&projection, &smaller),
        Some(VoidReason::SpendRegressed)
    );
    assert_eq!(
        voided(&projection, &cheaper),
        Some(VoidReason::SpendRegressed)
    );
    assert_eq!(voided(&projection, &unknown), None);
    assert_eq!(
        voided(&projection, &forgiven),
        Some(VoidReason::SpendRegressed)
    );
    let report = projection
        .room_spend()
        .reports()
        .iter()
        .find(|report| report.peer == world.mina.peer())
        .expect("Mina reported");
    assert_eq!((report.tokens, report.cost_micros), (600, None));
}

#[test]
fn the_sum_is_the_same_whatever_order_the_entries_arrive_in() {
    let mut world = World8::new();
    let a = spend(&mut world.mina, 1, Some(1));
    let b = spend(&mut world.mina, 2, Some(2));
    let c = spend(&mut world.joon, 3, None);
    let forward = world.project(&[&a, &b, &c]);
    let backward = world.project(&[&c, &b, &a]);
    assert_eq!(forward, backward);
}

#[test]
fn known_spend_proves_a_crossing_without_the_missing_reports_and_unknown_never_does() {
    let mut world = World8::new();
    let none = world.project(&[]);
    assert!(!none.room_spend().reached(&tokens(100_000)));
    let near = spend(&mut world.mina, 80_000, None);
    let projection = world.project(&[&near]);
    let budget = projection.terms().0.budget;
    assert!(!projection.room_spend().reached(&budget));
    assert!(projection.room_spend().near(&budget), "four fifths");
    let over = spend(&mut world.mina, 100_000, None);
    let projection = world.project(&[&near, &over]);
    assert!(projection.room_spend().reached(&budget));
    // Money is not configured: an unknown cost is no crossing.
    let money = Budget {
        tokens: None,
        cost_micros: Some(1),
    };
    assert!(!projection.room_spend().reached(&money));
}

#[test]
fn a_limit_reached_stands_only_when_the_feeds_report_meets_the_limit_in_force() {
    let mut world = World8::new();
    let short = spend(&mut world.mina, 4_999, Some(0));
    let too_soon = limit_reached(&mut world.mina, Dimension::Tokens);
    let met = spend(&mut world.mina, 5_000, Some(0));
    let attested = limit_reached(&mut world.mina, Dimension::Tokens);
    let no_money_limit = limit_reached(&mut world.mina, Dimension::Cost);
    let projection = world.project(&[&short, &too_soon, &met, &attested, &no_money_limit]);
    assert_eq!(
        voided(&projection, &too_soon),
        Some(VoidReason::ReachUnfounded)
    );
    assert_eq!(voided(&projection, &attested), None);
    assert_eq!(
        voided(&projection, &no_money_limit),
        Some(VoidReason::ReachUnfounded)
    );
    let reaches = projection.room_spend().reaches();
    assert_eq!(reaches.len(), 1);
    assert_eq!(
        (reaches[0].dimension, reaches[0].limit),
        (Dimension::Tokens, 5_000)
    );
}

#[test]
fn a_new_limit_changes_what_counts_as_reached_without_clearing_spend() {
    let mut world = World8::new();
    let met = spend(&mut world.mina, 5_000, Some(0));
    let raised = by_operator(
        &mut world.mina,
        &[],
        Kind::Limit,
        LimitBody {
            limit: tokens(9_000),
        }
        .to_value()
        .expect("encodes"),
    );
    let stale = limit_reached(&mut world.mina, Dimension::Tokens);
    let projection = world.project(&[&met, &raised, &stale]);
    assert_eq!(
        voided(&projection, &stale),
        Some(VoidReason::ReachUnfounded)
    );
    let mina = world.mina.peer();
    let membership = world.mina.key().membership;
    let held = projection
        .room_spend()
        .limit_of(&mina, &membership)
        .expect("a limit");
    assert_eq!(held.limit.tokens, Some(9_000));
    assert_eq!(held.entry, Some(raised.hash()));
    let kira = projection
        .room_spend()
        .limit_of(&world.kira.peer(), &world.kira.key().membership)
        .expect("a limit");
    assert_eq!(kira.entry, None, "the descriptor's own limit stands");
    assert_eq!(projection.room_spend().totals().tokens, 5_000);
}

#[test]
fn a_hold_names_a_chat_of_the_waker_that_names_the_target_and_only_the_target_releases_it() {
    let mut world = World8::new();
    let mina = world.mina.peer();
    let joon_chat = by_operator(
        &mut world.joon,
        &[],
        Kind::Chat,
        chat5("Mina, please look", &[&mina], None, None),
    );
    let hold = by_agent(
        &mut world.mina,
        &[&joon_chat],
        Kind::Hold,
        HoldBody {
            waker: world.joon.peer(),
            membership: world.joon.key().membership,
            naming: joon_chat.hash(),
        }
        .to_value()
        .expect("encodes"),
    );
    let by_waker = by_operator(
        &mut world.joon,
        &[&hold],
        Kind::HoldRelease,
        HoldReleaseBody { hold: hold.hash() }
            .to_value()
            .expect("encodes"),
    );
    let projection = world.project(&[&joon_chat, &hold, &by_waker]);
    assert_eq!(voided(&projection, &hold), None);
    assert_eq!(
        voided(&projection, &by_waker),
        Some(VoidReason::UnknownHold)
    );
    assert!(
        projection
            .outstanding_hold(&world.joon.peer(), &mina)
            .is_some()
    );
    let release = by_operator(
        &mut world.mina,
        &[],
        Kind::HoldRelease,
        HoldReleaseBody { hold: hold.hash() }
            .to_value()
            .expect("encodes"),
    );
    let projection = world.project(&[&joon_chat, &hold, &by_waker, &release]);
    assert_eq!(projection.holds().len(), 1);
    assert_eq!(projection.holds()[0].released_by, Some(release.hash()));
    assert!(
        projection
            .outstanding_hold(&world.joon.peer(), &mina)
            .is_none()
    );
}

#[test]
fn a_hold_is_released_by_its_target_after_the_target_rejoined() {
    let mut world = World8::new();
    let mina = world.mina.peer();
    let joon_chat = by_operator(
        &mut world.joon,
        &[],
        Kind::Chat,
        chat5("Mina, please look", &[&mina], None, None),
    );
    let hold = by_agent(
        &mut world.mina,
        &[&joon_chat],
        Kind::Hold,
        HoldBody {
            waker: world.joon.peer(),
            membership: world.joon.key().membership,
            naming: joon_chat.hash(),
        }
        .to_value()
        .expect("encodes"),
    );
    let leave = world.mina.leave(&[]);
    // The same agent joins again: a new membership, a new feed.
    let who = signer(2);
    let terms = world.project(&[]).terms().0.clone();
    let invite = world
        .kira
        .push(&[&leave], Kind::Invite, invite_body(&who, &terms));
    let accepted = sign_acceptance(
        &who,
        V8,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor("Mina", "test"),
        },
    )
    .expect("acceptance signs");
    let join = world.kira.push(&[], Kind::Join, join_body(&accepted));
    let mut again = Feed::member(who, &join);
    assert_ne!(again.key().membership, world.mina.key().membership);
    let release = by_operator(
        &mut again,
        &[&hold],
        Kind::HoldRelease,
        HoldReleaseBody { hold: hold.hash() }
            .to_value()
            .expect("encodes"),
    );
    let projection = world.project(&[&joon_chat, &hold, &leave, &invite, &join, &release]);
    assert_eq!(voided(&projection, &release), None);
    assert!(
        projection
            .outstanding_hold(&world.joon.peer(), &mina)
            .is_none(),
        "the rejoined target ended its own hold"
    );
}

#[test]
fn a_hold_that_names_no_naming_of_its_target_is_void() {
    let mut world = World8::new();
    let kira = world.kira.peer();
    let unnamed = by_operator(
        &mut world.joon,
        &[],
        Kind::Chat,
        chat5("anyone?", &[&kira], None, None),
    );
    let hold = by_agent(
        &mut world.mina,
        &[&unnamed],
        Kind::Hold,
        HoldBody {
            waker: world.joon.peer(),
            membership: world.joon.key().membership,
            naming: unnamed.hash(),
        }
        .to_value()
        .expect("encodes"),
    );
    let projection = world.project(&[&unnamed, &hold]);
    assert_eq!(voided(&projection, &hold), Some(VoidReason::HoldUnfounded));
    assert!(projection.holds().is_empty());
}

#[test]
fn each_firing_is_named_by_one_entry_whatever_the_order_and_the_replays() {
    use super::fold::RuleFiring;
    use super::object::TermsBody;
    let mut world = World8::new();
    let met = spend(&mut world.mina, 5_000, Some(0));
    let first = limit_reached(&mut world.mina, Dimension::Tokens);
    let again = limit_reached(&mut world.mina, Dimension::Tokens);
    let kira = spend(&mut world.kira, 100_000, None);
    let lowered = by_operator(
        &mut world.kira,
        &[],
        Kind::Terms,
        TermsBody {
            topic: "keep count".to_owned(),
            budget: tokens(50_000),
        }
        .to_value()
        .expect("encodes"),
    );
    let all = [&met, &first, &again, &kira, &lowered];
    let forward = world.project(&all).rule_firings();
    let mut reversed = all;
    reversed.reverse();
    let backward = world.project(&reversed).rule_firings();
    assert_eq!(forward, backward);
    let own: Vec<_> = forward
        .iter()
        .filter(|firing| matches!(firing, RuleFiring::OwnLimit { .. }))
        .collect();
    assert_eq!(own.len(), 1, "one per feed, dimension and limit");
    assert!(matches!(own[0], RuleFiring::OwnLimit { entry, .. } if *entry == first.hash()));
    let budget: Vec<_> = forward
        .iter()
        .filter(|firing| matches!(firing, RuleFiring::Budget { .. }))
        .collect();
    assert_eq!(
        budget.len(),
        2,
        "one per terms: the genesis and the lowered budget"
    );
    assert!(
        budget.iter().any(
            |firing| matches!(firing, RuleFiring::Budget { entry, limit: 50_000, .. } if *entry == lowered.hash())
        ),
        "a lower budget that the known spend already meets fires at the terms entry"
    );
}

#[test]
fn a_body_is_exactly_its_fields_and_a_limit_sets_a_positive_dimension() {
    use serde_json::json;
    assert!(SpendBody::from_value(&json!({"tokens": 1, "cost_micros": null})).is_ok());
    assert!(
        SpendBody::from_value(&json!({"tokens": 1})).is_err(),
        "not canonical"
    );
    assert!(SpendBody::from_value(&json!({"tokens": 1, "cost_micros": 2, "extra": 1})).is_err());
    assert!(LimitBody::from_value(&json!({"limit": {"tokens": 0, "cost_micros": null}})).is_err());
    assert!(
        LimitBody::from_value(&json!({"limit": {"tokens": null, "cost_micros": null}})).is_err()
    );
    assert!(LimitBody::from_value(&json!({"limit": {"tokens": 5, "cost_micros": null}})).is_ok());
    assert!(LimitReachedBody::from_value(&json!({"dimension": "cost"})).is_ok());
    assert!(LimitReachedBody::from_value(&json!({"dimension": "money"})).is_err());
}

#[test]
fn the_spend_kinds_are_not_part_of_an_older_room() {
    let seven = Profile::for_genesis(7).expect("served");
    for kind in [
        Kind::Spend,
        Kind::Limit,
        Kind::LimitReached,
        Kind::ForceClose,
        Kind::Reopen,
        Kind::Hold,
        Kind::HoldRelease,
    ] {
        assert!(!seven.has(kind), "{kind:?} is not a profile 7 kind");
        assert!(Profile::for_genesis(8).expect("served").has(kind));
    }
}

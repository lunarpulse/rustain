//! Tests of the bands the room view paints (Story 28.6, unit 6): below, at four fifths, and at
//! the limit, per dimension, by the known spend alone.

use super::super::fold_spend_tests::{World8, spend};
use super::super::item_tests::by_operator;
use super::super::profile::Kind;
use super::{Band, LeftView, StopNotice, Totals, accepted_from, spend_view, standing_notices};
use crate::adapters::shared_room::object::FeedKey;

#[test]
fn the_band_is_below_at_four_fifths_and_at_the_limit() {
    assert_eq!(Band::of(0, Some(100)), Band::Below);
    assert_eq!(Band::of(79, Some(100)), Band::Below);
    assert_eq!(Band::of(80, Some(100)), Band::Warning);
    assert_eq!(Band::of(99, Some(100)), Band::Warning);
    assert_eq!(Band::of(100, Some(100)), Band::Reached);
    assert_eq!(Band::of(u128::MAX / 8, Some(100)), Band::Reached);
}

#[test]
fn a_dimension_without_a_limit_has_no_band() {
    assert_eq!(Band::of(1_000_000, None), Band::Below);
}

#[test]
fn a_fraction_of_a_micro_dollar_limit_still_warns_at_the_exact_ratio() {
    // 5 x 4 >= 4 x 5: four fifths of 5 is exactly 4.
    assert_eq!(Band::of(4, Some(5)), Band::Warning);
    assert_eq!(Band::of(3, Some(5)), Band::Below);
}

#[test]
fn the_members_who_left_are_one_row_and_the_rows_add_up_to_the_total() {
    let mut world = World8::new();
    let kira = spend(&mut world.kira, 100, Some(10));
    let joon = spend(&mut world.joon, 50, Some(5));
    let mina = spend(&mut world.mina, 300, Some(30));
    let left = world.mina.leave(&[]);
    let projection = world.project(&[&kira, &joon, &mina, &left]);
    let view = spend_view(&projection, &world.kira.peer());
    let current: u64 = view.members.iter().filter_map(|member| member.tokens).sum();
    let gone = view.left.expect("somebody left");
    assert_eq!(
        gone,
        LeftView {
            members: 1,
            tokens: 300,
            cost_micros: 30,
            tokens_unknown: false,
            cost_unknown: false,
        }
    );
    assert_eq!(current + gone.tokens, view.tokens.known);
    assert!(
        view.members
            .iter()
            .all(|member| member.peer != world.mina.peer()),
        "a departed member has no member row"
    );
}

#[test]
fn nobody_left_means_no_left_row() {
    let world = World8::new();
    let view = spend_view(&world.project(&[]), &world.kira.peer());
    assert_eq!(view.left, None);
}

#[test]
fn a_member_whose_money_is_unknown_is_at_its_money_limit_by_its_own_account() {
    use super::super::object::Budget;
    use super::super::object_spend::LimitBody;
    let mut world = World8::new();
    // Kira has a money limit; her report cannot say what her money spent is.
    let limit = by_operator(
        &mut world.kira,
        &[],
        Kind::Limit,
        LimitBody {
            limit: Budget {
                tokens: None,
                cost_micros: Some(1_000),
            },
        }
        .to_value()
        .expect("encodes"),
    );
    let unknown = spend(&mut world.kira, 10, None);
    let projection = world.project(&[&limit, &unknown]);
    let view = spend_view(&projection, &world.kira.peer());
    assert_eq!(view.own_band, Band::Reached);
    let notices = standing_notices(
        &projection,
        &FeedKey::creator(world.kira.peer(), &world.genesis.room_id()),
    );
    assert!(
        notices
            .iter()
            .any(|notice| matches!(notice, StopNotice::OwnReached { .. })),
        "{notices:?}"
    );
    // A member that never reported is not blocked: nothing is unknown of its own account.
    let quiet = spend_view(&projection, &world.joon.peer());
    assert_eq!(quiet.own_band, Band::Below);
}

#[test]
fn a_floor_over_contributions_says_when_tokens_are_unknown_too() {
    let totals = Totals {
        tokens: 300,
        tokens_unknown: true,
        cost_micros: 90,
        cost_unknown: false,
    };
    let accepted = accepted_from(totals, 3);
    assert_eq!((accepted.tokens_each, accepted.cost_each_micros), (100, 30));
    assert!(accepted.tokens_unknown);
    assert!(!accepted.cost_unknown);
}

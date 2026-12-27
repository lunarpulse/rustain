//! The own allowance of one membership: reserve before the send, charge what was not
//! measured in full, and survive a crash exactly once.

use std::collections::HashMap;
use std::sync::Arc;

use super::object::{Budget, FeedKey, Hash32};
use super::object_spend::Dimension;
use super::spend_journal::{FAIL_APPENDS, JOURNAL_FILE, RoomAccount, SpendError};
use crate::domain::models::PeerId;
use crate::domain::models::pricing::PricingConfig;
use crate::domain::models::usage::TokenUsage;

fn feed(tag: &[u8]) -> FeedKey {
    FeedKey {
        author: PeerId::from_public_key(&[7u8; 32]).expect("a peer"),
        membership: Hash32::of(tag),
    }
}

fn pricing() -> Arc<HashMap<String, PricingConfig>> {
    Arc::new(HashMap::from([(
        "p/m".to_owned(),
        PricingConfig {
            input_per_million: 1.0,
            output_per_million: 2.0,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        },
    )]))
}

fn tokens(limit: u64) -> Budget {
    Budget {
        tokens: Some(limit),
        cost_micros: None,
    }
}

fn usage(tokens_in: u32, tokens_out: u32) -> TokenUsage {
    TokenUsage {
        tokens_in,
        tokens_out,
        parent_ctx: 0,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        reasoning_tokens: None,
    }
}

fn open(dir: &std::path::Path, limit: Budget) -> Arc<RoomAccount> {
    RoomAccount::recover(dir, &feed(b"m"), limit, pricing()).expect("recovers")
}

#[test]
fn the_last_fitting_request_goes_and_the_next_is_refused_with_nothing_held() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(100));
    let first = account.reserve("p", "m", 60, 40).expect("fits exactly");
    assert_eq!(
        account.reserve("p", "m", 1, 0).err(),
        Some(SpendError::Over {
            dimension: Dimension::Tokens
        })
    );
    assert_eq!(account.reading().outstanding_tokens, 100);
    first.settle(Some(&usage(10, 5))).expect("settles");
    let reading = account.reading();
    assert_eq!(reading.settled.tokens, 15);
    assert_eq!(reading.outstanding_tokens, 0);
    // What measured less than the reservation frees the difference, and only then.
    account
        .reserve("p", "m", 85, 0)
        .expect("85 fit now")
        .settle(None)
        .expect("settles");
    assert_eq!(account.reading().settled.tokens, 100);
}

#[test]
fn a_crash_after_the_reserve_charges_the_whole_reservation_once_however_often_it_restarts() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let account = open(dir.path(), tokens(1_000));
        let lost = account.reserve("p", "m", 300, 100).expect("fits");
        // The process dies after the endpoint took the request: nothing settles.
        std::mem::forget(lost);
    }
    let after = open(dir.path(), tokens(1_000));
    assert_eq!(after.reading().settled.tokens, 400);
    assert_eq!(after.reading().outstanding_tokens, 0);
    assert!(after.unpublished().is_some(), "the room has not seen it");
    drop(after);
    let again = open(dir.path(), tokens(1_000));
    assert_eq!(again.reading().settled.tokens, 400, "not charged twice");
    // And it cannot be spent again: 600 are left.
    assert!(again.reserve("p", "m", 601, 0).is_err());
    again
        .reserve("p", "m", 600, 0)
        .expect("the rest fits")
        .settle(None)
        .expect("settles");
}

#[test]
fn a_settlement_that_was_durable_is_not_charged_again_and_a_report_marks_it_published() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let account = open(dir.path(), tokens(1_000));
        account
            .reserve("p", "m", 100, 0)
            .expect("fits")
            .settle(Some(&usage(20, 10)))
            .expect("settles");
        let pending = account.unpublished().expect("unreported");
        assert_eq!(pending.tokens, 30);
        account.mark_published(pending.settles).expect("marked");
        assert!(account.unpublished().is_none());
    }
    let after = open(dir.path(), tokens(1_000));
    assert_eq!(after.reading().settled.tokens, 30);
    assert!(after.unpublished().is_none(), "the room has it already");
}

#[test]
fn a_dropped_reservation_is_charged_in_full() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(1_000));
    drop(account.reserve("p", "m", 50, 50).expect("fits"));
    assert_eq!(account.reading().settled.tokens, 100);
}

#[test]
fn a_request_refused_before_the_endpoint_is_given_back_and_stays_given_back_after_a_restart() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let account = open(dir.path(), tokens(100));
        account
            .reserve("p", "m", 100, 0)
            .expect("fits")
            .release()
            .expect("released");
        assert_eq!(account.reading().outstanding_tokens, 0);
        assert!(account.unpublished().is_none(), "nothing was spent");
        account
            .reserve("p", "m", 100, 0)
            .expect("the whole allowance is back")
            .release()
            .expect("released");
    }
    let after = open(dir.path(), tokens(100));
    assert_eq!(after.reading().settled.tokens, 0);
    assert!(after.unpublished().is_none());
}

#[test]
fn a_reserve_that_cannot_be_made_durable_reserves_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(100));
    FAIL_APPENDS.with(|left| left.set(1));
    assert_eq!(
        account.reserve("p", "m", 100, 0).err(),
        Some(SpendError::Journal)
    );
    assert_eq!(account.reading().outstanding_tokens, 0);
    account
        .reserve("p", "m", 100, 0)
        .expect("the whole allowance is still there")
        .settle(None)
        .expect("settles");
}

#[test]
fn a_settlement_that_cannot_be_journalled_frees_nothing_and_the_restart_charges_it_once() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let account = open(dir.path(), tokens(100));
        let held = account.reserve("p", "m", 100, 0).expect("fits");
        FAIL_APPENDS.with(|left| left.set(1));
        assert_eq!(
            held.settle(Some(&usage(1, 0))).err(),
            Some(SpendError::Journal)
        );
        assert_eq!(account.reading().outstanding_tokens, 100, "still held");
        assert!(account.reserve("p", "m", 1, 0).is_err());
    }
    let after = open(dir.path(), tokens(100));
    assert_eq!(after.reading().settled.tokens, 100);
    assert_eq!(after.reading().outstanding_tokens, 0);
}

#[test]
fn a_money_limit_needs_a_priced_route_and_a_fractional_micro_rounds_up() {
    let dir = tempfile::tempdir().expect("dir");
    let money = Budget {
        tokens: None,
        cost_micros: Some(10),
    };
    let account = open(dir.path(), money);
    assert_eq!(
        account.reserve("p", "unpriced", 1, 1).err(),
        Some(SpendError::Unpriced)
    );
    assert_eq!(account.reading().outstanding_tokens, 0);
    // The worst case of 3 + 1 tokens is a handful of micro-dollars, inside 10.
    let held = account.reserve("p", "m", 3, 1).expect("fits");
    assert!(account.reading().outstanding_cost_micros >= 5);
    // A measured 1 + 1 token costs 3 micro-dollars (rounded up, so 3 or 4 by float error).
    held.settle(Some(&usage(1, 1))).expect("settles");
    let first = account.reading().settled.cost_micros.expect("priced");
    assert!((3..=4).contains(&first));
    // A one-token call costs at least one whole micro-dollar, never a fraction.
    account
        .reserve("p", "m", 1, 0)
        .expect("fits")
        .settle(Some(&usage(1, 0)))
        .expect("settles");
    let second = account.reading().settled.cost_micros.expect("priced");
    assert!(second > first);
    // A request whose worst case no longer fits the money left is refused.
    assert_eq!(
        account.reserve("p", "m", 10, 10).err(),
        Some(SpendError::Over {
            dimension: Dimension::Cost
        })
    );
}

#[test]
fn an_unpriced_route_under_a_token_limit_leaves_the_cost_unknown_for_good() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(1_000));
    account
        .reserve("p", "m", 10, 0)
        .expect("fits")
        .settle(Some(&usage(10, 0)))
        .expect("settles");
    assert!(account.reading().settled.cost_micros.is_some());
    account
        .reserve("p", "unpriced", 10, 0)
        .expect("a token limit needs no price")
        .settle(Some(&usage(10, 0)))
        .expect("settles");
    assert_eq!(account.reading().settled.cost_micros, None);
    account
        .reserve("p", "m", 10, 0)
        .expect("fits")
        .settle(Some(&usage(10, 0)))
        .expect("settles");
    assert_eq!(
        account.reading().settled.cost_micros,
        None,
        "a later priced call does not erase it"
    );
    assert_eq!(account.reading().settled.tokens, 30);
}

#[test]
fn a_torn_last_line_was_never_acknowledged_and_a_damaged_middle_line_closes_the_account() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let account = open(dir.path(), tokens(1_000));
        account
            .reserve("p", "m", 10, 0)
            .expect("fits")
            .settle(None)
            .expect("settles");
    }
    let path = dir.path().join(JOURNAL_FILE);
    let mut text = std::fs::read(&path).expect("journal");
    text.extend_from_slice(b"{\"op\":\"reserve\",\"m\":\"");
    std::fs::write(&path, &text).expect("torn");
    let after = open(dir.path(), tokens(1_000));
    assert_eq!(after.reading().settled.tokens, 10);
    after
        .reserve("p", "m", 5, 0)
        .expect("still works")
        .settle(None)
        .expect("settles");
    drop(after);
    let mut damaged = std::fs::read(&path).expect("journal");
    damaged.splice(0..0, b"not json\n".iter().copied());
    std::fs::write(&path, &damaged).expect("damaged");
    assert_eq!(
        RoomAccount::recover(dir.path(), &feed(b"m"), tokens(1_000), pricing()).err(),
        Some(SpendError::Corrupt)
    );
}

#[test]
fn another_membership_has_its_own_account_in_the_same_file() {
    let dir = tempfile::tempdir().expect("dir");
    let mine = open(dir.path(), tokens(100));
    let other = RoomAccount::recover(dir.path(), &feed(b"other"), tokens(100), pricing())
        .expect("recovers");
    mine.reserve("p", "m", 100, 0)
        .expect("fits")
        .settle(None)
        .expect("settles");
    other
        .reserve("p", "m", 100, 0)
        .expect("its own 100")
        .settle(None)
        .expect("settles");
    assert!(mine.reserve("p", "m", 1, 0).is_err());
}

#[test]
fn two_simultaneous_last_fitting_requests_reserve_once() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(100));
    let granted: Vec<bool> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let account = Arc::clone(&account);
                scope.spawn(move || {
                    account
                        .reserve("p", "m", 100, 0)
                        .map(std::mem::forget)
                        .is_ok()
                })
            })
            .collect();
        runs.into_iter()
            .map(|run| run.join().expect("joined"))
            .collect()
    });
    assert_eq!(granted.iter().filter(|won| **won).count(), 1);
}

#[test]
fn lowering_the_limit_keeps_what_was_spent() {
    let dir = tempfile::tempdir().expect("dir");
    let account = open(dir.path(), tokens(1_000));
    account
        .reserve("p", "m", 500, 0)
        .expect("fits")
        .settle(None)
        .expect("settles");
    account.set_limit(tokens(400));
    assert!(account.reserve("p", "m", 1, 0).is_err());
    assert_eq!(account.reading().settled.tokens, 500);
    account.set_limit(tokens(600));
    account
        .reserve("p", "m", 100, 0)
        .expect("fits again")
        .settle(None)
        .expect("settles");
}

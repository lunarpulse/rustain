//! The rules for what a link may say, and how a receipt reads to the person who said it.

use super::*;
use crate::domain::models::conversation_delivery::{HeldReason, LastConfirmed, NotSentReason};

#[test]
fn only_words_with_something_in_them_that_fit_a_message_go_and_never_a_hold() {
    assert_eq!(check_say("ok", DeliveryMode::Steer), Ok(()));
    assert_eq!(check_say("ok", DeliveryMode::Queue), Ok(()));
    assert_eq!(check_say("ok", DeliveryMode::Interrupt), Ok(()));
    assert_eq!(check_say("", DeliveryMode::Steer), Err(SayRefusal::Empty));
    assert_eq!(
        check_say(" \n\t", DeliveryMode::Queue),
        Err(SayRefusal::Empty)
    );
    let longest = "x".repeat(MAX_BODY_BYTES);
    assert_eq!(check_say(&longest, DeliveryMode::Steer), Ok(()));
    let over = "x".repeat(MAX_BODY_BYTES + 1);
    assert_eq!(
        check_say(&over, DeliveryMode::Steer),
        Err(SayRefusal::TooLong)
    );
    assert_eq!(check_say("ok", DeliveryMode::Hold), Err(SayRefusal::Hold));
}

#[test]
fn a_held_message_reads_as_held_and_never_as_success() {
    let held = DeliveryReceipt::Held(HeldReason::UnsolicitedDefault);
    assert_eq!(send_state(&held), SendState::Held);
    let words = said_words(&held, false);
    assert!(words.starts_with("held"), "{words}");
    for success in [DeliveryReceipt::Admitted, DeliveryReceipt::Queued] {
        assert_ne!(send_state(&success), SendState::Held);
    }
    assert!(said_words(&held, true).starts_with("later: held"));
}

#[test]
fn every_kind_of_receipt_has_its_own_state() {
    let cases = [
        (DeliveryReceipt::Queued, SendState::Queued),
        (DeliveryReceipt::Admitted, SendState::Admitted),
        (
            DeliveryReceipt::Refused(RefusalReason::InterruptNotPermitted),
            SendState::Refused,
        ),
        (
            DeliveryReceipt::Refused(RefusalReason::Expired),
            SendState::Expired,
        ),
        (
            DeliveryReceipt::NotSent(NotSentReason::Preflight),
            SendState::NotSent,
        ),
        (
            DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            SendState::Unknown,
        ),
    ];
    for (receipt, state) in cases {
        assert_eq!(send_state(&receipt), state, "{receipt:?}");
    }
    let refused = said_words(
        &DeliveryReceipt::Refused(RefusalReason::InterruptNotPermitted),
        false,
    );
    assert!(refused.contains("interrupt is not permitted"), "{refused}");
}

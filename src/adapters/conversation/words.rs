//! The one table that turns a delivery receipt into words (CC-6; AC7's wording), shared by
//! every adapter that shows one: the paired conversation's thread and stage line, and a
//! local session's send results and its writer's view. Every match is exhaustive, so a new
//! receipt or reason cannot be left without words.

use crate::domain::models::conversation_delivery::{
    DeliveryReceipt, HeldReason, LastConfirmed, NotSentReason, QuotaScope, RefusalReason,
};

/// A receipt as words. It states only what the receipt proves: `unknown` names the last
/// confirmed milestone and offers no resend.
#[must_use]
pub fn receipt_words(receipt: &DeliveryReceipt) -> String {
    match receipt {
        DeliveryReceipt::Queued => "queued".to_owned(),
        DeliveryReceipt::Held(reason) => format!("held: {}", held_words(reason)),
        DeliveryReceipt::Admitted => "admitted".to_owned(),
        DeliveryReceipt::Answered(_) => "answered".to_owned(),
        DeliveryReceipt::Refused(reason) => format!("refused: {}", refusal_words(*reason)),
        DeliveryReceipt::NotSent(reason) => format!("not sent: {}", not_sent_words(*reason)),
        DeliveryReceipt::Unknown(last) => format!("unknown({})", milestone_word(*last)),
    }
}

fn milestone_word(last: LastConfirmed) -> &'static str {
    match last {
        LastConfirmed::Nothing => "nothing confirmed",
        LastConfirmed::Queued => "queued",
        LastConfirmed::Held => "held",
        LastConfirmed::Admitted => "admitted",
    }
}

pub fn held_words(reason: &HeldReason) -> String {
    match reason {
        HeldReason::UnsolicitedDefault => "sent on its own, waits for the operator".to_owned(),
        HeldReason::ExplicitHold => "hold mode, waits for the operator".to_owned(),
        HeldReason::WakeLimit {
            scope,
            limit,
            window_secs,
        } => {
            let who = match scope {
                QuotaScope::Peer => "",
                QuotaScope::Session => "session ",
            };
            format!("wake limit {who}{limit} per {window_secs} s")
        }
        HeldReason::ColdStart => "starting up, waits for the operator".to_owned(),
    }
}

pub fn refusal_words(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::ConsentDeclined => "declined by the receiving operator",
        RefusalReason::StaleIncarnation => "that session no longer exists",
        RefusalReason::Expired => "expired before it was taken",
        RefusalReason::ConflictingReuse => "message id reused with other content",
        RefusalReason::InterruptNotPermitted => "interrupt is not permitted for this peer",
        RefusalReason::StaleStep => "the step it named was gone",
        RefusalReason::UnknownParent => "no such ask",
        RefusalReason::ForeignParent => "not an ask of this peer",
        RefusalReason::ParentReserved => "another reply to that ask is waiting",
        RefusalReason::ParentConsumed => "that ask was already answered",
        RefusalReason::MailboxFull => "mailbox full",
        RefusalReason::Dropped => "dropped, mailbox full",
        RefusalReason::WriterDiscarded => "discarded by the receiving operator",
        RefusalReason::Revoked => "pairing revoked",
        RefusalReason::ProviderRefused => "the provider refused the request",
        RefusalReason::NotDispatched => "never reached a model",
        RefusalReason::NotAdmitted => "not admitted",
        RefusalReason::GroupRetired => "its group was retired before admission",
    }
}

pub fn not_sent_words(reason: NotSentReason) -> &'static str {
    match reason {
        NotSentReason::StoreUnavailable => "the send record cannot be written",
        NotSentReason::StoreFull => "the send record is full",
        NotSentReason::NotAuthorized => "no permission to send to this peer",
        NotSentReason::Preflight => "nothing could be written",
    }
}

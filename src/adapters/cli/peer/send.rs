//! `rustain peer send <alias>` — one message in a paired conversation (Story 26.3).
//!
//! The words and the argument rules only; the daemon that owns the transport does
//! the work, exactly as for `peer probe`. The command reads the message from
//! standard input, hands it to the running owner, and then streams **body-free**
//! lines (ids and receipts) until the attempt reaches a terminal state or the
//! deadline. It takes no writer lease, answers no dialog, and cannot decide a
//! message the receiver holds: a held message waits for the receiving host's own
//! writer, and this command only ever says so.
//!
//! Every receipt is stated at the strength its evidence earned (ADR-26-3-01 §5):
//! `queued` and `held` are the receiver's mailbox, `admitted` is the provider
//! accepting the request that carried the text, `answered` is a matched reply, and
//! none of them says the work finished.

use clap::ValueEnum;

use crate::domain::models::conversation_delivery::{
    AskAddressee, DeliveryMode, DeliveryReceipt, HeldReason, LastConfirmed, NotSentReason,
    QuotaScope, RefusalReason,
};

/// Largest message the command accepts from standard input (32 KiB, ADR §4).
pub const MAX_SEND_BYTES: usize = crate::domain::models::conversation_delivery::MAX_BODY_BYTES;

/// How long `peer send` follows an attempt by default, in seconds.
pub const DEFAULT_WAIT_SECS: u64 = 60;

/// When the receiver reads the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    /// After the current step's result, in the next request (the default).
    Steer,
    /// Not inside a busy turn: after the whole turn ends.
    Queue,
    /// Ask to stop the exact running step first, when the receiving host's profile allows
    /// it for you; otherwise it is refused and the step finishes.
    Interrupt,
    /// Wait for the receiving host's own operator, even when idle.
    Hold,
}

impl From<ModeArg> for DeliveryMode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::Steer => Self::Steer,
            ModeArg::Queue => Self::Queue,
            ModeArg::Interrupt => Self::Interrupt,
            ModeArg::Hold => Self::Hold,
        }
    }
}

/// Who an ask is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AskArg {
    Agent,
    Operator,
}

impl From<AskArg> for AskAddressee {
    fn from(ask: AskArg) -> Self {
        match ask {
            AskArg::Agent => Self::Agent,
            AskArg::Operator => Self::Operator,
        }
    }
}

/// A `THREAD/MESSAGE` ask handle as `--reply-to` takes it.
#[must_use]
pub fn parse_reply_to(text: &str) -> Option<(String, String)> {
    let (thread, message) = text.split_once('/')?;
    (!thread.is_empty() && !message.is_empty() && !message.contains('/'))
        .then(|| (thread.to_owned(), message.to_owned()))
}

/// Why a send never left this host. Every arm sends nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendRefusal {
    EmptyMessage,
    TooLarge,
    /// `--reply-to` is not `THREAD/MESSAGE`.
    BadReplyTo,
    /// `--thread` is not a valid identifier.
    BadThread,
}

/// Validate what standard input carried.
///
/// # Errors
///
/// A message that is empty, or longer than [`MAX_SEND_BYTES`], is refused here and
/// never shortened: a clipped message is a different claim than the one typed.
pub fn validate_body(body: &str) -> Result<(), SendRefusal> {
    if body.trim().is_empty() {
        return Err(SendRefusal::EmptyMessage);
    }
    if body.len() > MAX_SEND_BYTES {
        return Err(SendRefusal::TooLarge);
    }
    Ok(())
}

/// The operator line for a send refused before anything was sent.
#[must_use]
pub fn refusal_text(alias: &str, refusal: &SendRefusal) -> String {
    match refusal {
        SendRefusal::EmptyMessage => format!(
            "Cannot send to {alias}: the message on standard input is empty. Nothing was sent."
        ),
        SendRefusal::TooLarge => format!(
            "Cannot send to {alias}: the message is longer than {MAX_SEND_BYTES} bytes. Nothing \
             was sent, and nothing was shortened."
        ),
        SendRefusal::BadReplyTo => format!(
            "Cannot send to {alias}: --reply-to takes THREAD/MESSAGE, as shown beside an ask. \
             Nothing was sent."
        ),
        SendRefusal::BadThread => format!(
            "Cannot send to {alias}: a thread id is 1 to 64 letters, digits or . _ : -. Nothing \
             was sent."
        ),
    }
}

/// The first line, once the attempt exists. Ids only: no text.
#[must_use]
pub fn submitted_text(alias: &str, thread: &str, message: &str) -> String {
    format!("-> {alias} thread {thread} message {message}: sent for delivery.")
}

fn refusal_words(reason: &RefusalReason) -> &'static str {
    match reason {
        RefusalReason::ConsentDeclined => "declined by the receiving host",
        RefusalReason::StaleIncarnation => "that session has ended; start a new message",
        RefusalReason::Expired => "the signed message had expired",
        RefusalReason::ConflictingReuse => "that message id was already used for other text",
        RefusalReason::InterruptNotPermitted => "interrupt is not permitted for you there",
        RefusalReason::StaleStep => "the step it named is no longer running",
        RefusalReason::UnknownParent => "no open ask by that id",
        RefusalReason::ForeignParent => "that ask is not yours to answer",
        RefusalReason::ParentReserved => "another reply to that ask is waiting",
        RefusalReason::ParentConsumed => "that ask was already answered",
        RefusalReason::MailboxFull => "the receiving mailbox is full",
        RefusalReason::Dropped => "dropped to make room for newer messages",
        RefusalReason::WriterDiscarded => "discarded by the receiving host's operator",
        RefusalReason::Revoked => "the pairing was revoked",
        RefusalReason::ProviderRefused => "the model provider refused the request",
        RefusalReason::NotDispatched => "it never reached a model request",
        RefusalReason::NotAdmitted => "the receiving host did not admit the frame",
        RefusalReason::GroupRetired => "another message of its group was retired first",
    }
}

fn held_words(reason: &HeldReason) -> String {
    match reason {
        HeldReason::UnsolicitedDefault => {
            "unsolicited messages wait for the receiving host's operator".to_owned()
        }
        HeldReason::ExplicitHold => {
            "sent as hold; waits for the receiving host's operator".to_owned()
        }
        HeldReason::WakeLimit {
            scope,
            limit,
            window_secs,
        } => {
            let scope = match scope {
                QuotaScope::Peer => "peer",
                QuotaScope::Session => "session",
            };
            format!("wake limit {limit} per {window_secs} s ({scope})")
        }
        HeldReason::ColdStart => "the receiving session just started".to_owned(),
    }
}

fn not_sent_words(reason: &NotSentReason) -> &'static str {
    match reason {
        NotSentReason::StoreUnavailable => "this host could not record the attempt first",
        NotSentReason::StoreFull => "too many attempts are still unresolved here",
        NotSentReason::NotAuthorized => "conversation is not enabled for that peer on this host",
        NotSentReason::Preflight => {
            "that peer cannot hold a conversation (not a confirmed pairing, an older build, or it \
             has conversation off)"
        }
    }
}

/// One line for one receipt. `late` marks evidence that arrived after the attempt
/// turned unknown; it is shown beside the unknown, never instead of it.
#[must_use]
pub fn receipt_text(alias: &str, receipt: &DeliveryReceipt, late: bool) -> String {
    let prefix = if late { "later, " } else { "" };
    let body = match receipt {
        DeliveryReceipt::Queued => format!("queued at {alias}."),
        DeliveryReceipt::Held(reason) => format!("held at {alias}: {}.", held_words(reason)),
        DeliveryReceipt::Admitted => format!(
            "admitted: {alias}'s model request that carried it was accepted. This is not \
             completion."
        ),
        DeliveryReceipt::Answered(reply) => {
            format!("answered by {alias} (reply {}).", reply.as_str())
        }
        DeliveryReceipt::Refused(reason) => {
            format!(
                "refused by {alias}: {}. It had no effect there.",
                refusal_words(reason)
            )
        }
        DeliveryReceipt::NotSent(reason) => {
            format!(
                "not sent: {}. Nothing left this host.",
                not_sent_words(reason)
            )
        }
        DeliveryReceipt::Unknown(last) => {
            let confirmed = match last {
                LastConfirmed::Nothing => "nothing confirmed",
                LastConfirmed::Queued => "last confirmed: queued",
                LastConfirmed::Held => "last confirmed: held",
                LastConfirmed::Admitted => "last confirmed: admitted",
            };
            format!("unknown: may have reached {alias} ({confirmed}). Do not resend blindly.")
        }
    };
    format!("{prefix}{body}")
}

/// The closing line when following stopped at the deadline with the attempt still
/// open. Not a failure: the message is where its last receipt says.
#[must_use]
pub fn deadline_text(alias: &str, secs: u64) -> String {
    format!(
        "Stopped following after {secs} s. The last line above is where {alias}'s side stands; \
         that is not a failure."
    )
}

/// What the owner said when no conversation is composed.
#[must_use]
pub fn not_enabled_text() -> String {
    "Paired conversation is not enabled on this daemon. Nothing was sent.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_to_takes_exactly_thread_slash_message() {
        assert_eq!(
            parse_reply_to("t-1/m-2"),
            Some(("t-1".to_owned(), "m-2".to_owned()))
        );
        for bad in ["", "t-1", "/m", "t/", "a/b/c"] {
            assert_eq!(parse_reply_to(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_unknown_attempt_never_reads_as_sent_or_refused() {
        let text = receipt_text(
            "srv",
            &DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            false,
        );
        assert!(text.contains("Do not resend blindly"));
        assert!(!text.contains("refused") && !text.contains("not sent"));
    }
}

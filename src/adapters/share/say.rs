//! Story 26.4 S3 — what a guest says to the watched agent.
//!
//! A guest's words are an ordinary paired message from the guest's host to the host that made
//! the link, through the one conversation link the daemon already has: srv's own receiver
//! decides whether it is held (the default), queued, steered in or allowed to interrupt, by the
//! same rules as for any paired peer. Nothing here grants anything. This module only refuses
//! what a link may not even ask for: words with nothing in them, words too long for a message,
//! and a hold, which would park the guest's own message on the guest's own side.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::adapters::conversation::words::{not_sent_words, receipt_words};
use crate::adapters::daemon::protocol::SendState;
use crate::adapters::rap::{ConversationLink, Observation, SendRequest};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    AttemptId, DeliveryIntent, DeliveryMode, DeliveryReceipt, LocalAuthor, MAX_BODY_BYTES,
    RefusalReason, ThreadId,
};
use crate::domain::ports::conversation_delivery::SubmitError;

/// Why words are not sent at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SayRefusal {
    Empty,
    TooLong,
    Hold,
}

impl SayRefusal {
    /// The sentence a person reads.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::Empty => "There is nothing to send.",
            Self::TooLong => "That is longer than a message may be.",
            Self::Hold => {
                "A link cannot ask srv to hold a message. Choose steer, queue or interrupt."
            }
        }
    }
}

/// Whether `text` may be sent in `mode`.
///
/// # Errors
/// The first rule it breaks.
pub fn check_say(text: &str, mode: DeliveryMode) -> Result<(), SayRefusal> {
    if text.trim().is_empty() {
        return Err(SayRefusal::Empty);
    }
    if text.len() > MAX_BODY_BYTES {
        return Err(SayRefusal::TooLong);
    }
    if mode == DeliveryMode::Hold {
        return Err(SayRefusal::Hold);
    }
    Ok(())
}

/// Where a send stands, from the receipt it is shown by.
#[must_use]
pub fn send_state(receipt: &DeliveryReceipt) -> SendState {
    match receipt {
        DeliveryReceipt::Queued => SendState::Queued,
        DeliveryReceipt::Admitted => SendState::Admitted,
        DeliveryReceipt::Held(_) => SendState::Held,
        DeliveryReceipt::Refused(RefusalReason::Expired) => SendState::Expired,
        DeliveryReceipt::Refused(_) => SendState::Refused,
        DeliveryReceipt::NotSent(_) => SendState::NotSent,
        DeliveryReceipt::Unknown(_) => SendState::Unknown,
        DeliveryReceipt::Answered(_) => SendState::Answered,
    }
}

/// A receipt as the reader shows it: a held message says so and never reads as success.
#[must_use]
pub fn said_words(receipt: &DeliveryReceipt, late: bool) -> String {
    let words = receipt_words(receipt);
    if late {
        format!("later: {words}")
    } else {
        words
    }
}

/// One accepted send: the attempt to follow and the thread later words continue.
#[derive(Clone, Debug)]
pub struct Sent {
    pub attempt: AttemptId,
    pub thread: ThreadId,
}

/// The paired conversation, as a guest's host uses it.
#[async_trait]
pub trait SayPort: Send + Sync {
    /// Submit `body` to `peer`. Success is an attempt to follow, never a delivery.
    async fn submit(
        &self,
        peer: &PeerId,
        body: String,
        mode: DeliveryMode,
        thread: Option<ThreadId>,
    ) -> Result<Sent, String>;

    /// News of `attempt` after `after`, waiting up to `wait` for some.
    async fn observe(
        &self,
        attempt: &AttemptId,
        after: usize,
        wait: Duration,
    ) -> Option<Observation>;
}

/// The daemon's own conversation link.
pub struct ConversationSay(pub Arc<ConversationLink>);

#[async_trait]
impl SayPort for ConversationSay {
    async fn submit(
        &self,
        peer: &PeerId,
        body: String,
        mode: DeliveryMode,
        thread: Option<ThreadId>,
    ) -> Result<Sent, String> {
        let request = SendRequest {
            peer: peer.clone(),
            author: LocalAuthor::Writer,
            thread,
            intent: DeliveryIntent::Text,
            mode,
            body,
        };
        match self.0.submit_request(request).await {
            Ok(submitted) => Ok(Sent {
                attempt: submitted.attempt,
                thread: submitted.thread,
            }),
            Err(SubmitError::NotSent(reason)) => {
                Err(format!("not sent: {}", not_sent_words(reason)))
            }
        }
    }

    async fn observe(
        &self,
        attempt: &AttemptId,
        after: usize,
        wait: Duration,
    ) -> Option<Observation> {
        self.0.observe(attempt, after, wait).await
    }
}

#[cfg(test)]
#[path = "say_tests.rs"]
mod tests;

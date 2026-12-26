//! What the reader's writer does with a link that grants control (Story 26.4, slice S3): say
//! something to the watched agent, and stop its running turn.
//!
//! Both are the holder's acts over the same paired connection as everything else of a link.
//! The role is asked of the open reader's own facts (what the issuer granted) before anything
//! leaves this host, and asked again by the issuer, which is the one that decides: a link
//! without control is refused at srv whatever this host does. A Say is an ordinary paired
//! message to the host that made the link, so srv's own receiver decides its fate and the
//! writer is told in the receipt's words, a held one as held.

use std::sync::Arc;
use std::time::Duration;

use super::protocol::{ReaderEvent, ShareOutcome};
use super::server::NOT_WRITER;
use super::share_compose::{Events, Inner, refused};
use crate::adapters::share::say::{SayPort, check_say, said_words, send_state};
use crate::adapters::share::{PrivateText, Role, ShareRefusal, ShareReply};
use crate::domain::models::conversation_delivery::{AttemptId, DeliveryMode, DeliveryReceipt};

/// How long one wait for news of a send lasts.
const WAIT: Duration = Duration::from_secs(30);
/// How many waits one send is followed for: a message parked for the operator is followed for
/// as long as a receipt can still change.
const FOLLOW: usize = 240;

const NO_SESSION: &str = "No session is open.";
const NOT_CONTROL: &str = "This is a view-only link. Ask srv's operator for a control link.";
const NOT_FOLLOWING: &str = "The reader is not following the session right now.";
const NO_SAY: &str = "Saying needs paired conversation on this host.";

impl Inner {
    /// Say `text` to the watched agent in `mode`, for the writer `conn`.
    pub(super) async fn say(
        self: &Arc<Self>,
        text: &PrivateText,
        mode: DeliveryMode,
        conn: u64,
    ) -> ShareOutcome {
        let Some(port) = self.say.get().cloned() else {
            return refused(NO_SAY);
        };
        if let Err(refusal) = check_say(text.expose(), mode) {
            return refused(refusal.words());
        }
        let (origin, events, thread) = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
                return refused(NO_SESSION);
            };
            if !self.lease_ok(conn) {
                *slot = None;
                return refused(NOT_WRITER);
            }
            if reader
                .holder
                .facts()
                .is_none_or(|facts| facts.role != Role::Control)
            {
                return refused(NOT_CONTROL);
            }
            if !reader.holder.is_following() {
                return refused(NOT_FOLLOWING);
            }
            (
                reader.holder.issuer().clone(),
                reader.events.clone(),
                reader.thread.clone(),
            )
        };
        let sent = match port
            .submit(&origin, text.expose().to_owned(), mode, thread)
            .await
        {
            Ok(sent) => sent,
            Err(words) => return refused(&words),
        };
        if let Some(reader) = self
            .reader
            .lock()
            .as_mut()
            .filter(|reader| reader.conn == conn)
        {
            reader.thread.get_or_insert(sent.thread);
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(follow(port, sent.attempt, events));
        }
        ShareOutcome::Done
    }

    /// Stop the turn `turn` for the writer `conn`: only the turn the issuer last named, only
    /// with control. The issuer's answer is the outcome; a stop is never taken as done on a
    /// silence.
    pub(super) async fn stop_turn(self: &Arc<Self>, turn: u64, conn: u64) -> ShareOutcome {
        let (origin, op) = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
                return refused(NO_SESSION);
            };
            if !self.lease_ok(conn) {
                *slot = None;
                return refused(NOT_WRITER);
            }
            match reader.holder.stop(turn) {
                Ok(op) => (reader.holder.issuer().clone(), op),
                Err(why) => return refused(why.words()),
            }
        };
        match self.lane.deliver(&origin, op).await {
            Ok(ShareReply::Accepted) => ShareOutcome::Done,
            Ok(ShareReply::Refused(refusal)) => refused(stop_words(refusal)),
            Ok(ShareReply::Granted(_)) => refused("srv answered something unexpected."),
            Err(_) => refused("srv did not answer. The stop may not have happened."),
        }
    }
}

/// What the issuer's refusal of a stop means to a person.
fn stop_words(refusal: ShareRefusal) -> &'static str {
    match refusal {
        ShareRefusal::Stale => "That turn is no longer running. Nothing was stopped.",
        ShareRefusal::NotPermitted => "srv does not let this link stop a turn.",
        ShareRefusal::Off => "Sharing is off on srv.",
        ShareRefusal::Expired
        | ShareRefusal::NotAudience
        | ShareRefusal::Fenced
        | ShareRefusal::Superseded => "This link no longer works. Nothing was stopped.",
        ShareRefusal::Overflow | ShareRefusal::Malformed | ShareRefusal::Unsupported => {
            "srv could not take that. Nothing was stopped."
        }
    }
}

/// Tell the reader what becomes of one send, in the receipt's words, until its receipt can no
/// longer change or the reader is gone.
async fn follow(port: Arc<dyn SayPort>, attempt: AttemptId, events: Events) {
    let mut after = 0;
    let mut last: Option<DeliveryReceipt> = None;
    for _ in 0..FOLLOW {
        let Some(news) = port.observe(&attempt, after, WAIT).await else {
            return;
        };
        after = news.next;
        for observed in news.events {
            let event = ReaderEvent::Said {
                words: said_words(&observed.receipt, observed.late),
                state: send_state(&observed.receipt),
            };
            if events.send(event).is_err() {
                return;
            }
            if !observed.late {
                last = Some(observed.receipt);
            }
        }
        if news.terminal && !matches!(last, Some(DeliveryReceipt::Unknown(_))) {
            return;
        }
    }
}

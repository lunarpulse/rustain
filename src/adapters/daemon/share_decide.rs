//! What the reader's writer does with a dialog its link was offered (Story 26.4, slice S4):
//! answer it, over the same paired connection as everything else of a link.
//!
//! The holder judges the answer first (the link grants deciding, the dialog is still open, the
//! answer is one it takes) and srv judges it again, as the only one that decides. Nothing is
//! said to be done until srv says so: srv's acceptance is [`ReaderEvent::Decided`] and then the
//! card's close; a refusal is [`ReaderEvent::NotDone`], with the card closed when the refusal
//! is final (the dialog is decided, gone or fenced); a silence leaves the card open and says the
//! decision may not have been made.

use std::sync::Arc;

use super::protocol::{GuestDecisionRef, ReaderAct, ReaderEvent, ShareOutcome};
use super::server::NOT_WRITER;
use super::share_compose::{Events, Inner, refused};
use crate::adapters::share::{Decision, ShareRefusal, ShareReply};

const NO_SESSION: &str = "No session is open.";

impl Inner {
    /// Hand an answer to the reader's own task and answer at once; what became of it comes
    /// back as the reader's events.
    pub(super) fn decide_dialog(
        self: &Arc<Self>,
        decision: GuestDecisionRef,
        outcome: Decision,
        conn: u64,
    ) -> ShareOutcome {
        let events = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_ref().filter(|reader| reader.conn == conn) else {
                return refused(NO_SESSION);
            };
            let events = reader.events.clone();
            if !self.lease_ok(conn) {
                *slot = None;
                return refused(NOT_WRITER);
            }
            events
        };
        let inner = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    inner.run_decide(decision, outcome, conn, &events).await;
                });
                ShareOutcome::Done
            }
            Err(_) => refused(NO_SESSION),
        }
    }

    async fn run_decide(
        self: &Arc<Self>,
        decision: GuestDecisionRef,
        outcome: Decision,
        conn: u64,
        events: &Events,
    ) {
        let not_done = |reason: String| {
            let _ = events.send(ReaderEvent::NotDone {
                act: ReaderAct::Decide,
                reason,
            });
        };
        let (origin, op) = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
                return not_done(NO_SESSION.to_owned());
            };
            if !self.lease_ok(conn) {
                *slot = None;
                return not_done(NOT_WRITER.to_owned());
            }
            match reader.holder.decide(&decision, &outcome) {
                Ok(op) => (reader.holder.issuer().clone(), op),
                Err(why) => return not_done(why.words().to_owned()),
            }
        };
        let reply = self.lane.deliver(&origin, op).await;
        match reply {
            Ok(ShareReply::Accepted) => {
                let _ = events.send(ReaderEvent::Decided {
                    decision: decision.clone(),
                    outcome,
                });
                self.close_card(conn, &decision, events);
            }
            Ok(ShareReply::Refused(refusal)) => {
                not_done(decide_words(refusal).to_owned());
                // Every refusal of a decision is final for that card: decided elsewhere,
                // gone, fenced, or not a thing this link may do.
                self.close_card(conn, &decision, events);
            }
            Ok(ShareReply::Granted(_)) => {
                not_done("srv answered something unexpected.".to_owned());
            }
            Err(_) => {
                not_done(
                    "srv did not answer. The decision may not have been made; the dialog closes \
                     if it was."
                        .to_owned(),
                );
            }
        }
    }

    /// The dialog is over for this reader: the holder forgets it and its card closes.
    fn close_card(&self, conn: u64, decision: &GuestDecisionRef, events: &Events) {
        let closed = {
            let mut slot = self.reader.lock();
            slot.as_mut()
                .filter(|reader| reader.conn == conn)
                .and_then(|reader| {
                    reader
                        .holder
                        .close_offer(&decision.request_id, &decision.offer_id)
                })
        };
        if let Some(event) = closed {
            let _ = events.send(event);
        }
    }
}

/// What the issuer's refusal of a decision means to a person.
fn decide_words(refusal: ShareRefusal) -> &'static str {
    match refusal {
        ShareRefusal::Stale => "That dialog was already decided or is gone. Nothing was changed.",
        ShareRefusal::NotPermitted => {
            "srv does not let this link decide that. Nothing was decided."
        }
        ShareRefusal::Off => "Sharing is off on srv. Nothing was decided.",
        ShareRefusal::Fenced
        | ShareRefusal::Expired
        | ShareRefusal::NotAudience
        | ShareRefusal::Superseded => "This link no longer works. Nothing was decided.",
        ShareRefusal::Overflow | ShareRefusal::Malformed | ShareRefusal::Unsupported => {
            "srv could not take that. Nothing was decided."
        }
    }
}

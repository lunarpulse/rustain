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

use super::protocol::{ReaderAct, ReaderEvent, ShareOutcome};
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
    /// Hand a Say to the reader's own task and answer at once: what becomes of it comes back as
    /// the reader's events (a refusal as [`ReaderEvent::NotDone`], then receipts), never by
    /// holding the writer's connection for a round trip to srv. `say` is the reader's number
    /// of this Say. Refused here only when there is no reader of this writer to tell.
    pub(super) fn say(
        self: &Arc<Self>,
        text: &PrivateText,
        mode: DeliveryMode,
        say: u32,
        conn: u64,
    ) -> ShareOutcome {
        let events = match self.reader_events(conn) {
            Ok(events) => events,
            Err(outcome) => return outcome,
        };
        let (inner, text) = (Arc::clone(self), text.expose().to_owned());
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(reason) = inner.run_say(text, mode, say, conn, &events).await {
                        let _ = events.send(ReaderEvent::NotDone {
                            act: ReaderAct::Say(say),
                            reason,
                        });
                    }
                });
                ShareOutcome::Done
            }
            Err(_) => refused(NO_SESSION),
        }
    }

    /// The events of the reader `conn` opened, if it is the writer's and the lease is live.
    fn reader_events(&self, conn: u64) -> Result<Events, ShareOutcome> {
        let mut slot = self.reader.lock();
        let Some(reader) = slot.as_ref().filter(|reader| reader.conn == conn) else {
            return Err(refused(NO_SESSION));
        };
        let events = reader.events.clone();
        if !self.lease_ok(conn) {
            *slot = None;
            return Err(refused(NOT_WRITER));
        }
        Ok(events)
    }

    async fn run_say(
        self: &Arc<Self>,
        text: String,
        mode: DeliveryMode,
        say: u32,
        conn: u64,
        events: &Events,
    ) -> Result<(), String> {
        let port = self.say.get().cloned().ok_or(NO_SAY)?;
        check_say(&text, mode).map_err(|refusal| refusal.words().to_owned())?;
        let (origin, thread) = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
                return Err(NO_SESSION.to_owned());
            };
            if !self.lease_ok(conn) {
                *slot = None;
                return Err(NOT_WRITER.to_owned());
            }
            if reader
                .holder
                .facts()
                .is_none_or(|facts| facts.role != Role::Control)
            {
                return Err(NOT_CONTROL.to_owned());
            }
            if !reader.holder.is_following() {
                return Err(NOT_FOLLOWING.to_owned());
            }
            (reader.holder.issuer().clone(), reader.thread.clone())
        };
        let sent = port.submit(&origin, text, mode, thread).await?;
        if let Some(reader) = self
            .reader
            .lock()
            .as_mut()
            .filter(|reader| reader.conn == conn)
        {
            reader.thread.get_or_insert(sent.thread);
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(follow(port, sent.attempt, say, events.clone()));
        }
        Ok(())
    }

    /// Hand a stop of `turn` to the reader's own task and answer at once; a stop that did not
    /// happen, or that srv did not answer, comes back as [`ReaderEvent::NotDone`].
    pub(super) fn stop_turn(self: &Arc<Self>, turn: u64, conn: u64) -> ShareOutcome {
        let events = match self.reader_events(conn) {
            Ok(events) => events,
            Err(outcome) => return outcome,
        };
        let inner = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(reason) = inner.run_stop(turn, conn).await {
                        let _ = events.send(ReaderEvent::NotDone {
                            act: ReaderAct::Stop,
                            reason,
                        });
                    }
                });
                ShareOutcome::Done
            }
            Err(_) => refused(NO_SESSION),
        }
    }

    /// Only the turn the issuer last named, only with control; the issuer's answer is the
    /// outcome, and a stop is never taken as done on a silence.
    async fn run_stop(self: &Arc<Self>, turn: u64, conn: u64) -> Result<(), String> {
        let (origin, op) = {
            let mut slot = self.reader.lock();
            let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
                return Err(NO_SESSION.to_owned());
            };
            if !self.lease_ok(conn) {
                *slot = None;
                return Err(NOT_WRITER.to_owned());
            }
            match reader.holder.stop(turn) {
                Ok(op) => (reader.holder.issuer().clone(), op),
                Err(why) => return Err(why.words().to_owned()),
            }
        };
        match self.lane.deliver(&origin, op).await {
            Ok(ShareReply::Accepted) => Ok(()),
            Ok(ShareReply::Refused(refusal)) => Err(stop_words(refusal).to_owned()),
            Ok(ShareReply::Granted(_)) => Err("srv answered something unexpected.".to_owned()),
            Err(_) => Err("srv did not answer. The stop may not have happened.".to_owned()),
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
async fn follow(port: Arc<dyn SayPort>, attempt: AttemptId, say: u32, events: Events) {
    let mut after = 0;
    let mut last: Option<DeliveryReceipt> = None;
    for _ in 0..FOLLOW {
        let Some(news) = port.observe(&attempt, after, WAIT).await else {
            return;
        };
        after = news.next;
        for observed in news.events {
            let event = ReaderEvent::Said {
                say,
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

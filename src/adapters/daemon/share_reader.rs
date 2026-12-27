//! The reader this daemon's writer opens on another host's link (Story 26.4, slice S2): the
//! holder's side, driven over the paired connection.
//!
//! One reader at a time, bound to the writer connection that opened it: its proof is that
//! writer's and goes nowhere else. The [`Holder`] decides every rule; this module is the I/O
//! around it: a task that sends the holder's operations one at a time and feeds each answer
//! back, a task that hands the events to the writer's connection in order, and a task that
//! tells the holder the time every second. When the writer's lease is gone the reader is
//! dropped with its proof, silently: the next writer inherits nothing.
//!
//! The issuer's frames (`Chunk`, `Delta`, `Counts`, `Turn`, `End`) reach the reader through the same
//! door as everything else ([`Inner::take_issuer_frame`]); only the host that issued the link
//! is believed, and only while the connection that opened the reader is the writer.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::protocol::{ReaderEvent, ReaderState, ShareOutcome};
use super::server::NOT_WRITER;
use super::share_compose::{Events, Inner, UNAVAILABLE, refused};
use crate::adapters::share::clock::ShareClock;
use crate::adapters::share::holder::{Holder, NoClock, Sent, Step};
use crate::adapters::share::lane::LaneFailure;
use crate::adapters::share::{LinkText, SHARING_OFF, ShareLink, ShareOp, ShareRefusal, ShareReply};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::ThreadId;

/// How often the holder is told the time.
const TICK: Duration = Duration::from_secs(1);

type Ops = mpsc::UnboundedSender<(ShareOp, Sent)>;

/// One open reader.
pub(super) struct Reader {
    pub(super) conn: u64,
    pub(super) holder: Holder,
    pub(super) events: Events,
    /// The thread this reader's words continue, once the first was sent.
    pub(super) thread: Option<ThreadId>,
    ops: Ops,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Reader {
    /// Hand a step to the tasks that carry it out: its events to the writer, its operation to
    /// the sender.
    fn dispatch(&self, step: Step) {
        for event in step.events {
            let _ = self.events.send(event);
        }
        if let Some(op) = step.send {
            let sent = sent_of(&op);
            let _ = self.ops.send((op, sent));
        }
    }
}

fn sent_of(op: &ShareOp) -> Sent {
    match op {
        ShareOp::Claim(_) => Sent::Claim,
        ShareOp::Resume(_) => Sent::Resume,
        ShareOp::Revoke(_) => Sent::Revoke,
        _ => Sent::Pull,
    }
}

impl Inner {
    pub(super) fn lease_ok(&self, conn: u64) -> bool {
        self.world.lease_live(conn)
    }

    /// Where the reader opened by `conn` stands, if it has one.
    pub(super) fn reader_state(&self, conn: u64) -> Option<ReaderState> {
        let now = self.clock.now();
        self.reader
            .lock()
            .as_ref()
            .filter(|reader| reader.conn == conn)
            .map(|reader| reader.holder.state(now))
    }

    /// Open the reader on `link` for the writer `conn`: parse it, check the host that made it
    /// is paired with this one, claim it. Everything after the claim is events.
    pub(super) async fn open_reader(self: &Arc<Self>, link: &LinkText, conn: u64) -> ShareOutcome {
        let Ok(parsed) = ShareLink::parse(link.expose()) else {
            return refused("That is not a link this version can open.");
        };
        if *parsed.origin() == self.local {
            return refused("That link was made by this host.");
        }
        let (inner, origin) = (Arc::clone(self), parsed.origin().clone());
        let ready = self
            .with(vec![origin.clone()], move |issuer, _, rows| {
                let (on, ended) = inner.live(issuer);
                let paired = rows
                    .iter()
                    .any(|row| row.peer == origin && row.grant.is_some());
                ((on, paired), ended)
            })
            .await;
        match ready {
            Some((true, true)) => {}
            Some((false, _)) => return refused(SHARING_OFF),
            Some((true, false)) => {
                return refused("This host is not paired with the host that made that link.");
            }
            None => return refused(UNAVAILABLE),
        }
        let now = self.clock.now();
        let mut holder = match Holder::open(&parsed, now) {
            Ok(holder) => holder,
            Err(NoClock) => return refused(&NoClock.to_string()),
        };
        let Some(claim) = holder.claim(now) else {
            return refused(UNAVAILABLE);
        };
        let Some(server) = self.server() else {
            return refused(UNAVAILABLE);
        };
        let mut slot = self.reader.lock();
        // The writer's lease is asked at the moment the reader is installed.
        if !server.writer_lease_live(conn) {
            return refused(NOT_WRITER);
        }
        if let Some(open) = slot.as_ref()
            && server.writer_lease_live(open.conn)
            && matches!(
                open.holder.state(now),
                ReaderState::Connecting { .. }
                    | ReaderState::Loading { .. }
                    | ReaderState::Live
                    | ReaderState::Disconnected
            )
        {
            return refused("A session is already open. Close it first.");
        }
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (ops_tx, ops_rx) = mpsc::unbounded_channel();
        let initial = ReaderState::Connecting { waited_ms: 0 };
        let _ = events_tx.send(ReaderEvent::State(initial));
        let _ = ops_tx.send((claim, Sent::Claim));
        let weak = Arc::downgrade(self);
        let tasks = vec![
            tokio::spawn(forward(weak.clone(), conn, events_rx)),
            tokio::spawn(send_ops(
                weak.clone(),
                conn,
                parsed.origin().clone(),
                ops_rx,
            )),
            tokio::spawn(tick(weak, conn)),
        ];
        *slot = Some(Reader {
            conn,
            holder,
            events: events_tx,
            thread: None,
            ops: ops_tx,
            tasks,
        });
        ShareOutcome::Done
    }

    /// Ask for the open reader's stream again over a new connection.
    pub(super) fn resume_reader(&self, conn: u64) -> ShareOutcome {
        self.restart_reader(conn, false)
    }

    /// Start the open reader's first load again, after it failed.
    pub(super) fn retry_reader(&self, conn: u64) -> ShareOutcome {
        self.restart_reader(conn, true)
    }

    fn restart_reader(&self, conn: u64, retry: bool) -> ShareOutcome {
        let mut slot = self.reader.lock();
        let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
            return refused("No session is open.");
        };
        if !self.lease_ok(conn) {
            *slot = None;
            return refused(NOT_WRITER);
        }
        let now = self.clock.now();
        let op = if retry {
            reader.holder.retry(now)
        } else {
            reader.holder.resume()
        };
        let Some(op) = op else {
            return refused("There is nothing to start again.");
        };
        if retry {
            let _ = reader
                .events
                .send(ReaderEvent::State(ReaderState::Connecting { waited_ms: 0 }));
        }
        let sent = sent_of(&op);
        let _ = reader.ops.send((op, sent));
        ShareOutcome::Done
    }

    /// The writer closes the reader: its grant is ended at the issuer, and its proof is gone.
    pub(super) fn close_reader(self: &Arc<Self>, conn: u64) -> ShareOutcome {
        let mut slot = self.reader.lock();
        if !slot.as_ref().is_some_and(|reader| reader.conn == conn) {
            return ShareOutcome::Done;
        }
        let Some(mut reader) = slot.take() else {
            return ShareOutcome::Done;
        };
        drop(slot);
        let origin = reader.holder.issuer().clone();
        if let Some(revoke) = reader.holder.close()
            && self.lease_ok(conn)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let lane = Arc::clone(&self.lane);
            runtime.spawn(async move {
                let _ = lane.deliver(&origin, revoke).await;
            });
        }
        ShareOutcome::Done
    }

    /// The host that issued the link the reader of writer connection `conn` watches.
    pub(super) fn reader_issuer(&self, conn: u64) -> Option<String> {
        let slot = self.reader.lock();
        slot.as_ref()
            .filter(|reader| reader.conn == conn)
            .map(|reader| reader.holder.issuer().as_str().to_owned())
    }

    /// Sharing was found off: the reader ends, and its writer is told why.
    pub(super) fn close_reader_for_off(self: &Arc<Self>) {
        let Some(reader) = self.reader.lock().take() else {
            return;
        };
        let (conn, weak) = (reader.conn, Arc::downgrade(self));
        drop(reader);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(server) = weak.upgrade().and_then(|inner| inner.server()) {
                    let event = ReaderEvent::State(ReaderState::Failed {
                        cause: "Sharing is off on this host.".to_owned(),
                    });
                    let _ = server.send_share_event(conn, event).await;
                }
            });
        }
    }

    /// One frame the issuer sent: the reader takes it only from the host that issued its link,
    /// and only while its writer is the writer.
    pub(super) fn take_issuer_frame(self: &Arc<Self>, from: &PeerId, op: ShareOp) -> ShareReply {
        let mut slot = self.reader.lock();
        let Some(reader) = slot.as_mut() else {
            return ShareReply::Refused(ShareRefusal::Expired);
        };
        if reader.holder.issuer() != from {
            return ShareReply::Refused(ShareRefusal::NotAudience);
        }
        if !self.lease_ok(reader.conn) {
            *slot = None;
            return ShareReply::Refused(ShareRefusal::Fenced);
        }
        let taken = match op {
            ShareOp::Chunk(body) => reader.holder.apply_chunk(&body),
            ShareOp::Delta(body) => reader.holder.apply_delta(&body),
            ShareOp::Counts(body) => reader.holder.apply_counts(&body),
            ShareOp::Offer(body) => reader.holder.apply_offer(&body),
            ShareOp::Withdraw(body) => reader.holder.apply_withdraw(&body),
            ShareOp::Turn(body) => reader.holder.apply_turn(&body),
            ShareOp::End(body) => reader.holder.apply_end(&body),
            _ => Err(ShareRefusal::NotPermitted),
        };
        match taken {
            Ok(step) => {
                reader.dispatch(step);
                ShareReply::Accepted
            }
            Err(refusal) => ShareReply::Refused(refusal),
        }
    }

    /// What one answer to the reader's own operation means to the holder.
    fn after_reply(&self, conn: u64, sent: Sent, result: Result<ShareReply, LaneFailure>) {
        let mut slot = self.reader.lock();
        let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
            return;
        };
        let now = self.clock.now();
        let step = match (sent, result) {
            (Sent::Claim | Sent::Resume, Ok(ShareReply::Granted(facts))) => {
                reader.holder.granted(facts)
            }
            (Sent::Claim | Sent::Resume, Ok(ShareReply::Accepted)) => {
                reader.holder.refused(ShareRefusal::Unsupported)
            }
            (Sent::Pull, Ok(ShareReply::Accepted | ShareReply::Granted(_)))
            | (Sent::Revoke, Ok(_)) => Step::default(),
            (_, Ok(ShareReply::Refused(refusal))) => reader.holder.refused(refusal),
            (_, Err(_)) => reader.holder.broken(sent, now),
        };
        reader.dispatch(step);
    }

    /// One second of the reader's life. `false` once the reader is over, replaced or its
    /// writer is gone.
    fn tick_reader(&self, conn: u64) -> bool {
        let mut slot = self.reader.lock();
        let Some(reader) = slot.as_mut().filter(|reader| reader.conn == conn) else {
            return false;
        };
        if !self.lease_ok(conn) {
            *slot = None;
            return false;
        }
        if reader.holder.is_over() {
            return false;
        }
        let step = reader.holder.tick(self.clock.now());
        reader.dispatch(step);
        true
    }
}

/// Hand the reader's events, in order, to the writer's connection.
async fn forward(inner: Weak<Inner>, conn: u64, mut events: mpsc::UnboundedReceiver<ReaderEvent>) {
    while let Some(event) = events.recv().await {
        let Some(server) = inner.upgrade().and_then(|inner| inner.server()) else {
            return;
        };
        if !server.send_share_event(conn, event).await {
            return;
        }
    }
}

/// Send the reader's operations one at a time and give each answer to the holder.
async fn send_ops(
    inner: Weak<Inner>,
    conn: u64,
    origin: PeerId,
    mut ops: mpsc::UnboundedReceiver<(ShareOp, Sent)>,
) {
    while let Some((op, sent)) = ops.recv().await {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        // Asked again at the moment of the effect.
        if !inner.lease_ok(conn) {
            let mut slot = inner.reader.lock();
            if slot.as_ref().is_some_and(|reader| reader.conn == conn) {
                *slot = None;
            }
            return;
        }
        let result = inner.lane.deliver(&origin, op).await;
        inner.after_reply(conn, sent, result);
    }
}

async fn tick(inner: Weak<Inner>, conn: u64) {
    loop {
        tokio::time::sleep(TICK).await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        if !inner.tick_reader(conn) {
            return;
        }
    }
}

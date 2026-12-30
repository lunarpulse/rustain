//! Sending what the status host owes its peers (Story 26.5), one peer at a time and never one
//! peer behind another.
//!
//! The host finds the owed frames each second. Each peer's frames go out in their own task, in
//! order, with at most one task in flight per peer. A peer that does not answer is left alone
//! for [`SILENT_FOR`]; the frames it missed are not queued (a report is found again from the
//! latest state, a renewal comes round again). So one offline host cannot delay another's
//! renewal past its expiry, and the loop that publishes and finds what is due never waits on
//! a network call.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::time::Instant;

use super::roster_status::{Outgoing, StatusHost};
use crate::adapters::rap::{StatusLane, StatusOp, StatusReply};
use crate::adapters::share::clock::ShareClock;
use crate::domain::models::PeerId;

/// How long one delivery may take before it is given up.
pub(super) const DELIVER_WITHIN: Duration = Duration::from_secs(10);
/// How long a peer that did not answer is left alone.
pub(super) const SILENT_FOR: Duration = Duration::from_secs(30);

/// One signed frame to a peer, and its answer.
#[async_trait]
pub(super) trait StatusWire: Send + Sync + 'static {
    /// `None`: nothing readable came back.
    async fn send(&self, to: &PeerId, op: StatusOp) -> Option<StatusReply>;
}

#[async_trait]
impl StatusWire for StatusLane {
    async fn send(&self, to: &PeerId, op: StatusOp) -> Option<StatusReply> {
        self.deliver(to, op).await.ok()
    }
}

#[derive(Default)]
struct Book {
    in_flight: HashSet<PeerId>,
    silent_until: HashMap<PeerId, Instant>,
}

pub(super) struct Dispatcher {
    host: Arc<StatusHost>,
    wire: Arc<dyn StatusWire>,
    clock: Arc<dyn ShareClock>,
    shutdown: tokio_util::sync::CancellationToken,
    book: Arc<Mutex<Book>>,
    /// Woken each time a peer's delivery task ends.
    ended: Arc<tokio::sync::Notify>,
}

impl Dispatcher {
    pub(super) fn new(
        host: Arc<StatusHost>,
        wire: Arc<dyn StatusWire>,
        clock: Arc<dyn ShareClock>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            host,
            wire,
            clock,
            shutdown,
            book: Arc::default(),
            ended: Arc::default(),
        }
    }

    /// Hand each peer its owed frames. Returns at once.
    pub(super) fn dispatch(&self, owed: Vec<Outgoing>) {
        let mut by_peer: Vec<(PeerId, Vec<StatusOp>)> = Vec::new();
        for Outgoing { to, op } in owed {
            match by_peer.iter_mut().find(|(peer, _)| *peer == to) {
                Some((_, ops)) => ops.push(op),
                None => by_peer.push((to, vec![op])),
            }
        }
        let now = Instant::now();
        for (peer, ops) in by_peer {
            let admitted = {
                let mut book = self.book.lock();
                book.silent_until.retain(|_, until| now < *until);
                let free =
                    !book.in_flight.contains(&peer) && !book.silent_until.contains_key(&peer);
                if free {
                    book.in_flight.insert(peer.clone());
                }
                free
            };
            if !admitted {
                for op in &ops {
                    self.unsent(&peer, op);
                }
                continue;
            }
            let (host, wire, clock) = (
                Arc::clone(&self.host),
                Arc::clone(&self.wire),
                Arc::clone(&self.clock),
            );
            let (book, shutdown) = (Arc::clone(&self.book), self.shutdown.clone());
            let ended = Arc::clone(&self.ended);
            tokio::spawn(async move {
                let task = deliver_all(&host, &*wire, &clock, &peer, ops);
                let answered = tokio::select! {
                    () = shutdown.cancelled() => true,
                    answered = task => answered,
                };
                {
                    let mut book = book.lock();
                    book.in_flight.remove(&peer);
                    if !answered {
                        book.silent_until.insert(peer, Instant::now() + SILENT_FOR);
                    }
                }
                ended.notify_waiters();
            });
        }
    }

    fn unsent(&self, peer: &PeerId, op: &StatusOp) {
        unsent(&self.host, peer, op);
    }

    /// Until no delivery to `peer` is in flight. It yields instead of parking, so a paused
    /// clock is not carried forward while another peer's delivery waits on its timeout.
    #[cfg(test)]
    pub(super) async fn quiet(&self, peer: &PeerId) {
        while self.book.lock().in_flight.contains(peer) {
            tokio::task::yield_now().await;
        }
    }

    /// Until no delivery is in flight.
    #[cfg(test)]
    pub(super) async fn idle(&self) {
        loop {
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if self.book.lock().in_flight.is_empty() {
                return;
            }
            ended.await;
        }
    }
}

fn unsent(host: &StatusHost, peer: &PeerId, op: &StatusOp) {
    if let StatusOp::Report(update) = op {
        host.unsent(peer, &update.session, update.epoch);
    }
}

/// Deliver one peer's frames in order; stop at the first that gets no answer. `false`: the
/// peer did not answer.
async fn deliver_all(
    host: &Arc<StatusHost>,
    wire: &dyn StatusWire,
    clock: &Arc<dyn ShareClock>,
    peer: &PeerId,
    ops: Vec<StatusOp>,
) -> bool {
    let mut ops = ops.into_iter();
    while let Some(op) = ops.next() {
        let answer = tokio::time::timeout(DELIVER_WITHIN, wire.send(peer, op.clone()))
            .await
            .ok()
            .flatten();
        let Some(reply) = answer else {
            unsent(host, peer, &op);
            ops.for_each(|rest| unsent(host, peer, &rest));
            return false;
        };
        match op {
            StatusOp::Subscribe(scope) => {
                let (host, peer, now) = (Arc::clone(host), peer.clone(), clock.now());
                let _ =
                    tokio::task::spawn_blocking(move || host.snapshot(&peer, &scope, reply, now))
                        .await;
            }
            StatusOp::Report(update) => {
                host.reported(peer, &update.session, update.epoch, reply);
            }
            StatusOp::End(_) => {}
        }
    }
    true
}

#[cfg(test)]
#[path = "roster_dispatch_tests.rs"]
mod tests;

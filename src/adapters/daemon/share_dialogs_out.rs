//! The one ordered sender each served link has for its dialog frames (Story 26.4, S4 review).
//!
//! An `Offer`, a `Withdraw` and a `Counts` of one link used to leave from tasks of their own,
//! so a withdrawal could overtake the offer it closed and counts could arrive out of order.
//! Now every one of them is queued, under the lock that changed the state they report, and one
//! task per link sends them in that order. Counts are read when they are sent, so a frame that
//! was queued early still carries the latest value. A withdrawal the holder never received is
//! kept and sent again when the holder resumes.

use std::sync::{Arc, Weak};

use tokio::sync::{mpsc, oneshot};

use super::share_compose::Inner;
use super::share_dialogs::{Dialogs, counts_frame};
use crate::adapters::share::{LinkId, ShareOp, ShareReply};
use crate::domain::models::PeerId;

/// The most withdrawals kept for one holder that could not be reached.
const MAX_OWED: usize = 64;
/// The most frames waiting to be sent to one link. A frame over it is not queued: an offer is
/// dropped (its call stays a count), a withdrawal is kept as owed, counts are told later.
pub(super) const MAX_QUEUED: usize = 64;

/// One thing to send to a link.
pub(super) enum Out {
    /// A frame; `taken` learns whether the holder accepted it.
    Frame {
        op: ShareOp,
        taken: Option<oneshot::Sender<bool>>,
    },
    /// The counts, as they are when this is sent.
    Counts,
}

/// Start the sending task of `link`; frames queued on the returned sender go to `peer` in
/// order, until the link's entry is dropped.
fn start(inner: Weak<Inner>, peer: PeerId, link: LinkId) -> mpsc::Sender<Out> {
    let (queue, mut inbox) = mpsc::channel(MAX_QUEUED);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            while let Some(out) = inbox.recv().await {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                if !inner.deliver_out(&peer, link, out).await {
                    return;
                }
            }
        });
    }
    queue
}

impl Dialogs {
    /// Queue `out` for `link`, starting its sender if it has none yet.
    pub(super) fn send(&mut self, inner: &Arc<Inner>, peer: &PeerId, link: LinkId, out: Out) {
        let queue = self
            .outbox
            .entry(link)
            .or_insert_with(|| start(Arc::downgrade(inner), peer.clone(), link));
        if let Err(mpsc::error::TrySendError::Full(out) | mpsc::error::TrySendError::Closed(out)) =
            queue.try_send(out)
        {
            self.not_queued(link, out);
        }
    }

    /// A frame the queue did not take: nothing is sent for it, and nothing stays open for it.
    fn not_queued(&mut self, link: LinkId, out: Out) {
        match out {
            Out::Frame { op, taken } => {
                if let Some(taken) = taken {
                    let _ = taken.send(false);
                }
                match op {
                    ShareOp::Offer(body) => {
                        self.offers.drop_offer(&link, &body.offer);
                    }
                    ShareOp::Withdraw(body) => self.owe(link, (body.request, body.offer)),
                    _ => {}
                }
            }
            Out::Counts => {}
        }
    }

    fn owe(&mut self, link: LinkId, withdrawn: (String, String)) {
        if self.outbox.contains_key(&link) {
            let owed = self.owed.entry(link).or_default();
            if owed.len() < MAX_OWED {
                owed.push(withdrawn);
            }
        }
    }

    /// How many frames wait for `link`.
    #[cfg(test)]
    pub(super) fn queued(&self, link: &LinkId) -> usize {
        self.outbox
            .get(link)
            .map_or(0, |queue| queue.max_capacity() - queue.capacity())
    }

    /// Queue the end of an offer for `link`, if anything was ever sent to it.
    pub(super) fn withdraw(&mut self, link: LinkId, request: &str, offer: String) {
        if self.outbox.contains_key(&link) {
            let out = Out::Frame {
                op: ShareOp::Withdraw(crate::adapters::share::WithdrawBody {
                    link,
                    request: request.to_owned(),
                    offer,
                }),
                taken: None,
            };
            if let Some(queue) = self.outbox.get(&link)
                && let Err(
                    mpsc::error::TrySendError::Full(out) | mpsc::error::TrySendError::Closed(out),
                ) = queue.try_send(out)
            {
                self.not_queued(link, out);
            }
        }
    }
}

impl Inner {
    /// Send one queued thing, if the link is still served and the thing still stands. `false`
    /// when the link is not served any more: its sender ends.
    async fn deliver_out(self: &Arc<Self>, peer: &PeerId, link: LinkId, out: Out) -> bool {
        let served = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            serving.peer_of(&link).is_some()
        };
        if !served {
            // An ended grant is sent nothing more, whatever was queued before its end.
            let mut dialogs = self.dialogs.lock();
            dialogs.outbox.remove(&link);
            dialogs.owed.remove(&link);
            if let Out::Frame {
                taken: Some(taken), ..
            } = out
            {
                let _ = taken.send(false);
            }
            return false;
        }
        let (op, taken) = match out {
            Out::Frame { op, taken } => (op, taken),
            Out::Counts => {
                let counts = self.dialogs.lock().counts;
                let Some(counts) = counts else {
                    return true;
                };
                (counts_frame(link, counts), None)
            }
        };
        // An offer whose withdrawal was queued behind it is not sent at all: the holder would
        // be shown a call that is over.
        if let ShareOp::Offer(body) = &op
            && !self.dialogs.lock().offers.is_open(&link, &body.offer)
        {
            if let Some(taken) = taken {
                let _ = taken.send(false);
            }
            return true;
        }
        let withdrawn = match &op {
            ShareOp::Withdraw(body) => Some((body.request.clone(), body.offer.clone())),
            _ => None,
        };
        let reply = self.lane.deliver(peer, op).await;
        if let Some(taken) = taken {
            let _ = taken.send(matches!(reply, Ok(ShareReply::Accepted)));
        }
        // The holder could not be reached: it must still hear that the offer is over.
        if reply.is_err()
            && let Some(withdrawn) = withdrawn
        {
            self.dialogs.lock().owe(link, withdrawn);
        }
        true
    }
}

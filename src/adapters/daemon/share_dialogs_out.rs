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
fn start(inner: Weak<Inner>, peer: PeerId, link: LinkId) -> mpsc::UnboundedSender<Out> {
    let (queue, mut inbox) = mpsc::unbounded_channel();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            while let Some(out) = inbox.recv().await {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                inner.deliver_out(&peer, link, out).await;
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
        let _ = queue.send(out);
    }

    /// Queue the end of an offer for `link`, if anything was ever sent to it.
    pub(super) fn withdraw(&self, link: LinkId, request: &str, offer: String) {
        if let Some(queue) = self.outbox.get(&link) {
            let _ = queue.send(Out::Frame {
                op: ShareOp::Withdraw(crate::adapters::share::WithdrawBody {
                    link,
                    request: request.to_owned(),
                    offer,
                }),
                taken: None,
            });
        }
    }
}

impl Inner {
    async fn deliver_out(self: &Arc<Self>, peer: &PeerId, link: LinkId, out: Out) {
        let (op, taken) = match out {
            Out::Frame { op, taken } => (op, taken),
            Out::Counts => {
                let counts = self.dialogs.lock().counts;
                let Some(counts) = counts else {
                    return;
                };
                (counts_frame(link, counts), None)
            }
        };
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
            let mut dialogs = self.dialogs.lock();
            if dialogs.outbox.contains_key(&link) {
                let owed = dialogs.owed.entry(link).or_default();
                if owed.len() < MAX_OWED {
                    owed.push(withdrawn);
                }
            }
        }
    }
}

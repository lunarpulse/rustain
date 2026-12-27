//! The creator's door to the approval fallback (Story 28.5, F6): the writer reviews the exact
//! call of a waiting member's host and answers it.
//!
//! `ReviewFallback` and `AnswerFallback` are the current trusted-local read-write writer's alone,
//! judged at dispatch and again immediately before an answer leaves. The private text of a call
//! goes to the asking connection alone, as a `FallbackReview` frame: never a room view, a mirror
//! broadcast, the record or a log. An allow rides only the offer a review of this connection
//! returned for this room and wait, once; a deny names the exact wait and needs no review. A
//! review that outlives its writer (a handoff, a lease that ended) is dropped, and a reply that
//! arrives after the lease changed is not delivered to anyone.
//!
//! Nothing is reported done that the waiting host did not confirm: `FallbackAnswered` is sent
//! only after the host's own answer, and "no answer" is `NotConfirmed`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, FallbackAnswerOutcome, FallbackChoice, FallbackReviewOutcome,
    GuestDecisionRef,
};
use crate::adapters::shared_room::{
    ApprovalLink, Detail, EntryHash, FallbackRefusal, RoomAnswer, RoomId,
};

/// How long a review stays answerable. A longer one is looked at again.
const REVIEW_LIFE: Duration = Duration::from_secs(10 * 60);
/// Reviews one daemon keeps open at once.
const MAX_REVIEWS: usize = 32;

struct Review {
    /// The offer the waiting host issued, for the allow that must carry it.
    offer: Option<String>,
    at: Instant,
}

/// What the creator's writer has open, per connection (the writer lease's epoch), room and wait.
pub(super) struct Fallbacks {
    link: Arc<ApprovalLink>,
    reviews: Mutex<HashMap<(u64, RoomId, EntryHash), Review>>,
}

impl Fallbacks {
    pub(super) fn new(link: Arc<ApprovalLink>) -> Arc<Self> {
        Arc::new(Self {
            link,
            reviews: Mutex::new(HashMap::new()),
        })
    }

    /// Drop every review whose writer no longer holds the lease or whose time is up.
    fn prune(&self, lease_live: impl Fn(u64) -> bool) {
        self.reviews
            .lock()
            .retain(|(conn, _, _), review| lease_live(*conn) && review.at.elapsed() < REVIEW_LIFE);
    }
}

impl AttachServer {
    /// One fallback frame: gate, act, then answer the asking connection alone.
    pub(super) async fn fallback_frame(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        frame: ClientFrame,
    ) {
        let answer = match frame {
            ClientFrame::ReviewFallback { room, wait } => {
                let outcome = self.review_fallback(conn_id, mode, tier, room, wait).await;
                // The writer may have changed while the waiting host was asked: the private
                // text goes to nobody then.
                let Some(outcome) = outcome else { return };
                DaemonFrame::FallbackReview {
                    room,
                    wait,
                    outcome,
                }
            }
            ClientFrame::AnswerFallback { room, wait, choice } => DaemonFrame::FallbackAnswered {
                room,
                wait,
                outcome: self
                    .answer_fallback(conn_id, mode, tier, room, wait, choice)
                    .await,
            },
            _ => return,
        };
        self.send_to(conn_id, answer).await;
    }

    /// The writer gate and the one bound room: the connection is the trusted-local read-write
    /// writer holding the lease, and `room` is this session's own.
    async fn fallback_gate(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        room: RoomId,
    ) -> Result<Arc<Fallbacks>, FallbackRefusal> {
        if tier != ConnectionTier::TrustedLocal
            || mode != AttachMode::ReadWrite
            || !self.writer_lease_live(conn_id)
        {
            return Err(FallbackRefusal::NotCreator);
        }
        let fallbacks = self
            .room_fallbacks
            .get()
            .cloned()
            .ok_or(FallbackRefusal::Unavailable)?;
        let host = self
            .shared_room_host()
            .ok_or(FallbackRefusal::Unavailable)?;
        let session = self.conversation.lock().await.id.clone();
        let bound = tokio::task::spawn_blocking(move || host.approval_room_of(&session).ok())
            .await
            .ok()
            .flatten();
        if bound != Some(room) {
            return Err(FallbackRefusal::Unavailable);
        }
        fallbacks.prune(|conn| self.writer_lease_live(conn));
        Ok(fallbacks)
    }

    async fn review_fallback(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        room: RoomId,
        wait: EntryHash,
    ) -> Option<FallbackReviewOutcome> {
        let refused = |reason| Some(FallbackReviewOutcome::Refused { reason });
        let fallbacks = match self.fallback_gate(conn_id, mode, tier, room).await {
            Ok(fallbacks) => fallbacks,
            Err(reason) => return refused(reason),
        };
        {
            let reviews = fallbacks.reviews.lock();
            if reviews.len() >= MAX_REVIEWS && !reviews.contains_key(&(conn_id, room, wait)) {
                return refused(FallbackRefusal::Busy);
            }
        }
        let reviewed = fallbacks.link.review(room, wait).await;
        // Judged again at the moment of delivery: the lease may have moved while the waiting
        // host was asked, and then the text is dropped, not sent to its next holder.
        if !self.writer_lease_live(conn_id) {
            return None;
        }
        let offer = match reviewed {
            Ok(offer) => offer,
            Err(reason) => return refused(reason),
        };
        match offer.detail {
            Detail::Exact { text, offer } => {
                fallbacks.reviews.lock().insert(
                    (conn_id, room, wait),
                    Review {
                        offer: Some(offer.clone()),
                        at: Instant::now(),
                    },
                );
                Some(FallbackReviewOutcome::Exact {
                    text,
                    decision: GuestDecisionRef {
                        request_id: wait.to_string(),
                        offer_id: offer,
                    },
                })
            }
            Detail::Unavailable => {
                fallbacks.reviews.lock().insert(
                    (conn_id, room, wait),
                    Review {
                        offer: None,
                        at: Instant::now(),
                    },
                );
                Some(FallbackReviewOutcome::Unavailable)
            }
        }
    }

    async fn answer_fallback(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        room: RoomId,
        wait: EntryHash,
        choice: FallbackChoice,
    ) -> FallbackAnswerOutcome {
        let refused = |reason| FallbackAnswerOutcome::Refused { reason };
        let fallbacks = match self.fallback_gate(conn_id, mode, tier, room).await {
            Ok(fallbacks) => fallbacks,
            Err(reason) => return refused(reason),
        };
        let answer = match choice {
            FallbackChoice::Deny => RoomAnswer::Deny,
            FallbackChoice::AllowOnce { decision } => {
                // Only the offer of this connection's own review of this wait, once. A review
                // that showed nothing whole has no offer, so nothing can be allowed.
                let held = fallbacks.reviews.lock().remove(&(conn_id, room, wait));
                match held.and_then(|review| review.offer) {
                    Some(offer) if offer == decision.offer_id => RoomAnswer::AllowOnce(decision),
                    _ => return refused(FallbackRefusal::Stale),
                }
            }
        };
        // The last word before the answer leaves.
        if !self.writer_lease_live(conn_id) {
            return refused(FallbackRefusal::NotCreator);
        }
        match fallbacks.link.submit(room, wait, &answer).await {
            Ok(outcome) => {
                fallbacks.reviews.lock().remove(&(conn_id, room, wait));
                FallbackAnswerOutcome::Applied { outcome }
            }
            Err(reason) => refused(reason),
        }
    }

    /// Open the creator's door over `link`. Once.
    pub(super) fn bind_room_fallbacks(&self, link: &Arc<ApprovalLink>) -> bool {
        self.room_fallbacks
            .set(Fallbacks::new(Arc::clone(link)))
            .is_ok()
    }
}

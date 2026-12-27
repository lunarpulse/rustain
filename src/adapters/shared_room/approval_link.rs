//! The private exchange of the approval fallback (Story 28.5, F5): one creator's host asks the
//! host that waits for the exact call, and answers it; the waiting host judges every request
//! at the effect.
//!
//! Both operations travel as ordinary room frames between current members: signed, bound to
//! the receiving host and judged by admission like any member frame, never over a share link.
//! A request is answered by a frame of its own (`approval_detail` reply, `fallback` result),
//! and a reply is read only when this host asked that member that question and still waits for
//! it, so a frame nobody asked for changes nothing. What did not come back is `NotConfirmed`,
//! never success.
//!
//! This module decides nothing about the call. [`FallbackBackend`] is the waiting host's brain
//! (the daemon's approval runtime and the room it is bound to); the link carries its words.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::link::RoomLink;
use super::local::RoomHost;
use super::object::{EntryHash, RoomId};
use super::object_approval::FallbackOutcome;
use super::wire::{
    ApprovalDetail, DetailReply, Fallback, FallbackRefusal, LinkRefusal, RoomOp, RoomReply,
    RoomRequest, WireChoice,
};
use crate::adapters::daemon::protocol::GuestDecisionRef;
use crate::adapters::share::PrivateText;
use crate::domain::models::PeerId;

/// The longest the creator's host waits for the waiting host's reply.
pub const REPLY_WAIT: Duration = Duration::from_secs(10);

/// What the waiting host shows of a call.
#[derive(Clone, PartialEq, Eq)]
pub enum Detail {
    /// The whole call, and the offer that lets exactly this call be allowed once.
    Exact { text: PrivateText, offer: String },
    /// The call cannot be shown whole. Nothing can be allowed; a deny still can.
    Unavailable,
}

impl std::fmt::Debug for Detail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact { text, .. } => write!(f, "Detail::Exact({text:?})"),
            Self::Unavailable => write!(f, "Detail::Unavailable"),
        }
    }
}

/// The answer to one review: the call as the waiting host shows it, for one wait.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateOffer {
    pub room: RoomId,
    pub wait: EntryHash,
    pub detail: Detail,
}

/// What the creator answers. `AllowOnce` names the offer the exact detail came with; `Deny`
/// names the wait and needs no detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomAnswer {
    AllowOnce(GuestDecisionRef),
    Deny,
}

impl RoomAnswer {
    /// The outcome this answer records when the waiting host accepts it.
    #[must_use]
    pub fn outcome(&self) -> FallbackOutcome {
        match self {
            Self::AllowOnce(_) => FallbackOutcome::AllowOnce,
            Self::Deny => FallbackOutcome::Deny,
        }
    }
}

/// The waiting host's side: judges a creator's request against its own approval runtime and the
/// room, at the effect.
#[async_trait]
pub trait FallbackBackend: Send + Sync {
    /// The exact call of `wait` for `signer`, with the offer that authorizes one allow of it.
    /// Judged before anything private is released.
    async fn detail(
        &self,
        signer: &PeerId,
        room: &RoomId,
        wait: EntryHash,
    ) -> Result<PrivateOffer, FallbackRefusal>;

    /// Carry out `choice` for `wait` if, and only if, every condition holds now. `Ok` means this
    /// host consumed the pending approval and recorded it; nothing else is success.
    async fn answer(
        &self,
        signer: &PeerId,
        room: &RoomId,
        wait: EntryHash,
        choice: RoomAnswer,
    ) -> Result<(), FallbackRefusal>;
}

type Key = (RoomId, EntryHash, PeerId);

/// The frames of the fallback, in both directions.
pub struct ApprovalLink {
    host: Arc<RoomHost>,
    link: Arc<RoomLink>,
    backend: OnceLock<Arc<dyn FallbackBackend>>,
    reviews: Mutex<HashMap<Key, oneshot::Sender<DetailReply>>>,
    answers: Mutex<HashMap<Key, oneshot::Sender<Result<FallbackOutcome, FallbackRefusal>>>>,
    /// Requests of each member being served now: a member cannot make this host do unbounded
    /// work, and the others' frames are not starved.
    serving: Arc<InFlight>,
}

/// Requests one member may have in flight at this host at once.
const MAX_SERVING: usize = 4;

/// The requests being served, per member and room: a member cannot make this host do unbounded
/// work, and the others' frames are not starved.
#[derive(Default)]
pub(super) struct InFlight {
    counts: Mutex<HashMap<(RoomId, PeerId), usize>>,
}

/// A request being served; ends the count when dropped, however the work ends.
pub(super) struct Place {
    flight: Arc<InFlight>,
    key: (RoomId, PeerId),
}

impl InFlight {
    /// Take one place of `from`'s requests in `room`, or `None` when it has them all.
    pub(super) fn take(self: &Arc<Self>, room: RoomId, from: &PeerId) -> Option<Place> {
        let mut counts = self.counts.lock();
        let count = counts.entry((room, from.clone())).or_insert(0);
        if *count >= MAX_SERVING {
            return None;
        }
        *count += 1;
        Some(Place {
            flight: Arc::clone(self),
            key: (room, from.clone()),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.flight.counts.lock();
        if let Some(count) = counts.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// Removes a waiter when the call that registered it ends, whatever way.
struct Waiter<'a, T> {
    map: &'a Mutex<HashMap<Key, T>>,
    key: Key,
}

impl<T> Drop for Waiter<'_, T> {
    fn drop(&mut self) {
        self.map.lock().remove(&self.key);
    }
}

impl ApprovalLink {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, link: Arc<RoomLink>) -> Arc<Self> {
        Arc::new(Self {
            host,
            link,
            backend: OnceLock::new(),
            reviews: Mutex::new(HashMap::new()),
            answers: Mutex::new(HashMap::new()),
            serving: Arc::new(InFlight::default()),
        })
    }

    /// Bind the waiting host's brain, once. Unbound, every request is answered `Unavailable`.
    pub fn bind_backend(&self, backend: Arc<dyn FallbackBackend>) -> bool {
        self.backend.set(backend).is_ok()
    }

    // ── the creator's host ───────────────────────────────────────────────────────────────────

    /// Ask the host that published `wait` for the exact call.
    ///
    /// # Errors
    ///
    /// The wait is not one the record shows, this host is not the room's creator, the waiting
    /// host refused, or nothing came back ([`FallbackRefusal::NotConfirmed`]).
    pub async fn review(
        &self,
        room: RoomId,
        wait: EntryHash,
    ) -> Result<PrivateOffer, FallbackRefusal> {
        let (owner, version) = self.target(room, wait).await?;
        let (tx, rx) = oneshot::channel();
        let key = (room, wait, owner.clone());
        {
            let mut reviews = self.reviews.lock();
            if reviews.contains_key(&key) {
                return Err(FallbackRefusal::Busy);
            }
            reviews.insert(key.clone(), tx);
        }
        let _waiter = Waiter {
            map: &self.reviews,
            key,
        };
        self.send(
            room,
            version,
            owner,
            RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait }),
        )
        .await?;
        let reply = tokio::time::timeout(REPLY_WAIT, rx)
            .await
            .map_err(|_| FallbackRefusal::NotConfirmed)?
            .map_err(|_| FallbackRefusal::NotConfirmed)?;
        let detail = match reply {
            DetailReply::Exact { offer, text } => Detail::Exact { text, offer },
            DetailReply::Unavailable => Detail::Unavailable,
            DetailReply::Refused(class) => return Err(class),
        };
        Ok(PrivateOffer { room, wait, detail })
    }

    /// Send the creator's answer for exactly `wait` and wait for the waiting host to say what it
    /// did. `Ok` only when it said it accepted.
    ///
    /// # Errors
    ///
    /// As [`Self::review`]; a lost reply is `NotConfirmed`, never a retry.
    pub async fn submit(
        &self,
        room: RoomId,
        wait: EntryHash,
        answer: &RoomAnswer,
    ) -> Result<FallbackOutcome, FallbackRefusal> {
        let (owner, version) = self.target(room, wait).await?;
        let (tx, rx) = oneshot::channel();
        let key = (room, wait, owner.clone());
        {
            let mut answers = self.answers.lock();
            if answers.contains_key(&key) {
                return Err(FallbackRefusal::Busy);
            }
            answers.insert(key.clone(), tx);
        }
        let _waiter = Waiter {
            map: &self.answers,
            key,
        };
        let choice = match answer {
            RoomAnswer::AllowOnce(decision) => WireChoice::AllowOnce {
                offer: decision.offer_id.clone(),
            },
            RoomAnswer::Deny => WireChoice::Deny,
        };
        self.send(
            room,
            version,
            owner,
            RoomOp::Fallback(Fallback::Answer { wait, choice }),
        )
        .await?;
        let result = tokio::time::timeout(REPLY_WAIT, rx)
            .await
            .map_err(|_| FallbackRefusal::NotConfirmed)?
            .map_err(|_| FallbackRefusal::NotConfirmed)?;
        // The waiting host's word on what it did must be the answer that was sent.
        match result {
            Ok(outcome) if outcome == answer.outcome() => Ok(outcome),
            Ok(_) => Err(FallbackRefusal::NotConfirmed),
            Err(class) => Err(class),
        }
    }

    /// The host to ask and the room's version, judged on a fresh read: this host is the room's
    /// creator and the record shows `wait` open.
    async fn target(
        &self,
        room: RoomId,
        wait: EntryHash,
    ) -> Result<(PeerId, u16), FallbackRefusal> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || {
            let me = host
                .approval_me()
                .map_err(|_| FallbackRefusal::Unavailable)?;
            let (creator, version) = host
                .approval_creator(&room)
                .map_err(|_| FallbackRefusal::Unavailable)?;
            if creator != me {
                return Err(FallbackRefusal::NotCreator);
            }
            let owner = host
                .approval_wait_owner(&room, &wait)
                .map_err(|_| FallbackRefusal::Unavailable)?
                .ok_or(FallbackRefusal::UnknownWait)?;
            Ok((owner, version))
        })
        .await
        .map_err(|_| FallbackRefusal::Unavailable)?
    }

    async fn send(
        &self,
        room: RoomId,
        version: u16,
        to: PeerId,
        op: RoomOp,
    ) -> Result<(), FallbackRefusal> {
        let request = RoomRequest {
            version,
            room,
            to,
            op,
        };
        let route = self
            .link
            .route(&request)
            .await
            .map_err(|_| FallbackRefusal::NotConfirmed)?;
        match self.link.send(&route, request).await {
            Ok(RoomReply::Accepted) => Ok(()),
            Ok(RoomReply::Refused(LinkRefusal::NotMember | LinkRefusal::UnknownRoom)) => {
                Err(FallbackRefusal::NotMember)
            }
            Ok(RoomReply::Refused(_)) | Err(_) => Err(FallbackRefusal::NotConfirmed),
        }
    }

    // ── the frames this host receives ────────────────────────────────────────────────────────

    /// A member's `approval_detail` or `fallback` frame, after admission. A request is taken
    /// and answered by a frame of its own; a reply is delivered to the call that asked.
    pub(super) fn on_frame(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        version: u16,
        op: RoomOp,
    ) -> RoomReply {
        match op {
            RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait }) => {
                let Some(place) = self.serving.take(room, &from) else {
                    return RoomReply::Refused(LinkRefusal::Busy);
                };
                let this = Arc::clone(self);
                tokio::spawn(async move {
                    let _place = place;
                    let reply = match this.backend.get() {
                        None => DetailReply::Refused(FallbackRefusal::Unavailable),
                        Some(backend) => match backend.detail(&from, &room, wait).await {
                            Ok(PrivateOffer {
                                detail: Detail::Exact { text, offer },
                                ..
                            }) => DetailReply::Exact { offer, text },
                            Ok(PrivateOffer {
                                detail: Detail::Unavailable,
                                ..
                            }) => DetailReply::Unavailable,
                            Err(class) => DetailReply::Refused(class),
                        },
                    };
                    let _ = this
                        .send(
                            room,
                            version,
                            from,
                            RoomOp::ApprovalDetail(ApprovalDetail::Reply { wait, reply }),
                        )
                        .await;
                });
                RoomReply::Accepted
            }
            RoomOp::ApprovalDetail(ApprovalDetail::Reply { wait, reply }) => {
                if let Some(waiting) = self.reviews.lock().remove(&(room, wait, from)) {
                    let _ = waiting.send(reply);
                }
                RoomReply::Accepted
            }
            RoomOp::Fallback(Fallback::Answer { wait, choice }) => {
                let Some(place) = self.serving.take(room, &from) else {
                    return RoomReply::Refused(LinkRefusal::Busy);
                };
                let this = Arc::clone(self);
                tokio::spawn(async move {
                    let _place = place;
                    let answer = match choice {
                        WireChoice::AllowOnce { offer } => {
                            RoomAnswer::AllowOnce(GuestDecisionRef {
                                request_id: wait.to_string(),
                                offer_id: offer,
                            })
                        }
                        WireChoice::Deny => RoomAnswer::Deny,
                    };
                    let outcome = answer.outcome();
                    let result = match this.backend.get() {
                        None => Err(FallbackRefusal::Unavailable),
                        Some(backend) => backend
                            .answer(&from, &room, wait, answer)
                            .await
                            .map(|()| outcome),
                    };
                    let _ = this
                        .send(
                            room,
                            version,
                            from,
                            RoomOp::Fallback(Fallback::Result {
                                wait,
                                outcome: result,
                            }),
                        )
                        .await;
                });
                RoomReply::Accepted
            }
            RoomOp::Fallback(Fallback::Result { wait, outcome }) => {
                if let Some(waiting) = self.answers.lock().remove(&(room, wait, from)) {
                    let _ = waiting.send(outcome);
                }
                RoomReply::Accepted
            }
            _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
        }
    }
}

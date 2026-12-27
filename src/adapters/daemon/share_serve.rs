//! The issuer's serving of a claimed link (Story 26.4, slice S2): the first load of the
//! session and then its live entries, to the one paired host that holds the link.
//!
//! The issuer answers a holder's frames and then, in a task of its own, sends the item the
//! holder's cursor asks for ([`HolderFeed`](crate::adapters::share::feed::HolderFeed)): the
//! credit is the cursor, so one item is in flight per holder. Every frame is judged by the
//! issuer first (audience, proof, connection generation, the grant's session and pairing),
//! and what is served is the projection's rows, never the session's own records.
//!
//! The first load is cut under the serving lock from the session's transcript as it is then,
//! with the feed's watermark taken in the same step, so the live entries after it are exactly
//! the ones not in it. Live entries reach [`Inner::publish`] from the one place the daemon
//! fans its events out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::protocol::{InterruptOutcome, InterruptRefusal, TurnGeneration};
use super::share_compose::Inner;
use crate::adapters::share::clock::{ShareClock, Tick};
use crate::adapters::share::feed::{Feed, HolderFeed, Pull};
use crate::adapters::share::issuer::{Admitted, ClaimDecision};
use crate::adapters::share::{
    Cursor, DecideBody, GrantFacts, LinkId, Role, ShareOp, ShareRefusal, ShareReply, TurnBody,
};
use crate::domain::models::PeerId;
use crate::infrastructure::runtime::event_bus::RawEvent;

/// One holder this issuer serves.
struct ServedHolder {
    peer: PeerId,
    role: Role,
    /// Whether the link may decide ordinary dialogs (control with the dialogs option).
    dialogs: bool,
    feed: HolderFeed,
}

/// The feed of the session and the holders served from it.
#[derive(Default)]
pub(super) struct Serving {
    feed: Feed,
    holders: HashMap<LinkId, ServedHolder>,
    /// When the issuer was last asked whether these grants still stand.
    swept: Option<Tick>,
}

impl Serving {
    /// Every holder served: where to send what all links are told (the counts).
    pub(super) fn all_holders(&self) -> Vec<(PeerId, LinkId)> {
        self.holders
            .iter()
            .map(|(link, held)| (held.peer.clone(), *link))
            .collect()
    }

    /// The holders offered ordinary dialogs: control links with the dialogs option.
    pub(super) fn dialog_holders(&self) -> Vec<(PeerId, LinkId)> {
        self.holders
            .iter()
            .filter(|(_, held)| held.role == Role::Control && held.dialogs)
            .map(|(link, held)| (held.peer.clone(), *link))
            .collect()
    }

    /// The paired host serving `link`, if it is still served.
    pub(super) fn peer_of(&self, link: &LinkId) -> Option<PeerId> {
        self.holders.get(link).map(|held| held.peer.clone())
    }
}

/// How often, at most, a published entry first asks the issuer whether the grants it feeds
/// still stand (a fence this daemon did not perform itself).
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// What the issuer decided about one holder frame, before anything is served.
enum Judged {
    Done(ShareReply),
    Claimed(Admitted),
    Resumed(Admitted, Cursor),
    Pulled(Cursor, LinkId),
    /// A stop of this turn, from a link that may stop.
    Stop(u64, String),
    /// An answer to an offered dialog, from a control link that may decide.
    Decide(DecideBody, String),
}

fn facts(admitted: &Admitted) -> GrantFacts {
    GrantFacts {
        role: admitted.role,
        dialogs: admitted.options.dialogs,
        generation: admitted.generation,
    }
}

fn decided(decision: ClaimDecision, then: impl FnOnce(Admitted) -> Judged) -> Judged {
    match decision {
        ClaimDecision::Accepted(admitted) => then(admitted),
        ClaimDecision::Refused(refusal) => Judged::Done(ShareReply::Refused(refusal)),
    }
}

impl Inner {
    /// One frame a holder sent, from the verified paired host `from`: judged, then served.
    pub(super) async fn serve(self: &Arc<Self>, from: &PeerId, op: ShareOp) -> ShareReply {
        let (inner, who) = (Arc::clone(self), from.clone());
        let judged = self
            .with(vec![from.clone()], move |issuer, now, rows| {
                let (on, mut ended) = inner.live(issuer);
                if !on {
                    return (Judged::Done(ShareReply::Refused(ShareRefusal::Off)), ended);
                }
                let judged = match op {
                    ShareOp::Claim(body) => {
                        decided(issuer.claim(&who, &body, now), Judged::Claimed)
                    }
                    ShareOp::Resume(body) => {
                        let cursor = body.cursor;
                        decided(issuer.resume(&who, &body), |admitted| {
                            Judged::Resumed(admitted, cursor)
                        })
                    }
                    ShareOp::Pull(body) => {
                        match issuer.check(&who, &body.link, &body.proof, body.generation) {
                            Ok(_) => Judged::Pulled(body.cursor, body.link),
                            Err(refusal) => Judged::Done(ShareReply::Refused(refusal)),
                        }
                    }
                    // A stop is the holder's, judged as the holder's and only for a link with
                    // control; a decision is not served yet.
                    ShareOp::Stop(body) => {
                        match issuer.check(&who, &body.link, &body.proof, body.generation) {
                            Ok(admitted) if admitted.role == Role::Control => {
                                let host = rows
                                    .iter()
                                    .find(|row| row.peer == who)
                                    .map_or_else(|| who.to_string(), |row| row.alias.clone());
                                Judged::Stop(body.turn, host)
                            }
                            Ok(_) => Judged::Done(ShareReply::Refused(ShareRefusal::NotPermitted)),
                            Err(refusal) => Judged::Done(ShareReply::Refused(refusal)),
                        }
                    }
                    // A decision is the holder's, judged as the holder's, and only for a
                    // control link that was given the dialogs option.
                    ShareOp::Decide(body) => {
                        match issuer.check(&who, &body.link, &body.proof, body.generation) {
                            Ok(admitted)
                                if admitted.role == Role::Control && admitted.options.dialogs =>
                            {
                                let host = rows
                                    .iter()
                                    .find(|row| row.peer == who)
                                    .map_or_else(|| who.to_string(), |row| row.alias.clone());
                                Judged::Decide(body, host)
                            }
                            Ok(_) => Judged::Done(ShareReply::Refused(ShareRefusal::NotPermitted)),
                            Err(refusal) => Judged::Done(ShareReply::Refused(refusal)),
                        }
                    }
                    ShareOp::Revoke(body) => match issuer.revoke_as_holder(&who, &body) {
                        Ok(mut ended_now) => {
                            // The holder asked for it: nobody is owed an end.
                            ended_now.claimed = false;
                            ended.push(ended_now);
                            Judged::Done(ShareReply::Accepted)
                        }
                        Err(refusal) => Judged::Done(ShareReply::Refused(refusal)),
                    },
                    ShareOp::Chunk(_)
                    | ShareOp::Delta(_)
                    | ShareOp::Counts(_)
                    | ShareOp::Offer(_)
                    | ShareOp::Withdraw(_)
                    | ShareOp::Turn(_)
                    | ShareOp::End(_) => {
                        Judged::Done(ShareReply::Refused(ShareRefusal::NotPermitted))
                    }
                };
                (judged, ended)
            })
            .await;
        match judged {
            None => ShareReply::Refused(ShareRefusal::Off),
            Some(Judged::Done(reply)) => reply,
            Some(Judged::Claimed(admitted)) => {
                if self.begin_feed(from, &admitted).await {
                    ShareReply::Granted(facts(&admitted))
                } else {
                    // The link was consumed by the claim: a grant that cannot be served is
                    // ended, not left a spent link nobody can use.
                    let link = admitted.link;
                    let _ = self
                        .with(Vec::new(), move |issuer, _, _| {
                            ((), issuer.revoke(&link).into_iter().collect())
                        })
                        .await;
                    ShareReply::Refused(ShareRefusal::Overflow)
                }
            }
            Some(Judged::Stop(turn, host)) => self.stop_guest_turn(turn, &host).await,
            Some(Judged::Decide(body, host)) => self.decide(body, &host).await,
            Some(Judged::Resumed(admitted, cursor)) => {
                match self.advance(from, admitted.link, cursor, true).await {
                    Ok(()) => {
                        if admitted.role == Role::Control {
                            self.send_turns(vec![(from.clone(), admitted.link)]);
                        }
                        if admitted.role == Role::Control && admitted.options.dialogs {
                            self.resend_dialogs(from, admitted.link);
                        } else {
                            self.send_counts_to(from, admitted.link);
                        }
                        ShareReply::Granted(facts(&admitted))
                    }
                    Err(refusal) => ShareReply::Refused(refusal),
                }
            }
            Some(Judged::Pulled(cursor, link)) => {
                match self.advance(from, link, cursor, false).await {
                    Ok(()) => ShareReply::Accepted,
                    Err(refusal) => ShareReply::Refused(refusal),
                }
            }
        }
    }

    pub(super) fn prune(&self, serving: &mut Serving) {
        for link in self.pruned.lock().drain(..) {
            serving.holders.remove(&link);
        }
    }

    /// Cut the first load for a holder that just claimed, and keep its place in the stream.
    /// `false` when the session cannot be shown (it is gone, or too large an envelope).
    async fn begin_feed(self: &Arc<Self>, from: &PeerId, admitted: &Admitted) -> bool {
        let link = admitted.link;
        let Some(server) = self.server() else {
            return false;
        };
        let mut serving = self.serving.lock().await;
        self.prune(&mut serving);
        let Some((rows, omitted)) = server.share_rows().await else {
            return false;
        };
        let snapshot = serving.feed.snapshot(rows, omitted);
        let feed = HolderFeed::new(link, snapshot, self.clock.now());
        serving.holders.insert(
            link,
            ServedHolder {
                peer: from.clone(),
                role: admitted.role,
                dialogs: admitted.options.dialogs,
                feed,
            },
        );
        drop(serving);
        if admitted.role == Role::Control {
            self.send_turns(vec![(from.clone(), link)]);
        }
        self.send_counts_to(from, link);
        true
    }

    /// Stop the turn a control link named, if it is still the one running.
    async fn stop_guest_turn(&self, turn: u64, host: &str) -> ShareReply {
        let Some(server) = self.server() else {
            return ShareReply::Refused(ShareRefusal::Off);
        };
        match server.interrupt_for_guest(TurnGeneration(turn)).await {
            InterruptOutcome::Interrupted => {
                // A stop from another machine is never silent: the operator is told, and the
                // log says which host's link stopped which turn.
                tracing::info!(host, turn, "a share link stopped the agent's running turn");
                server.notify_guest_stop(host).await;
                ShareReply::Accepted
            }
            InterruptOutcome::Refused {
                reason:
                    InterruptRefusal::Stale
                    | InterruptRefusal::NoActiveTurn
                    | InterruptRefusal::AlreadyInterrupted,
            } => ShareReply::Refused(ShareRefusal::Stale),
            InterruptOutcome::Refused { .. } => ShareReply::Refused(ShareRefusal::NotPermitted),
        }
    }

    /// The turn a stop can name changed: remember it, and tell every control link served.
    pub(super) async fn turn_changed(self: &Arc<Self>, generation: Option<u64>) {
        *self.turn.lock() = generation;
        let owed: Vec<(PeerId, LinkId)> = {
            let mut serving = self.serving.lock().await;
            // A grant that has ended is not told of a turn, whatever it has not been pruned
            // for yet.
            self.prune(&mut serving);
            serving
                .holders
                .iter()
                .filter(|(_, held)| held.role == Role::Control)
                .map(|(link, held)| (held.peer.clone(), *link))
                .collect()
        };
        self.send_turns(owed);
    }

    /// Tell each of these holders the turn a stop can name. Each frame carries the value as it
    /// is when it is sent, so frames that overtake one another still end on the latest.
    fn send_turns(self: &Arc<Self>, to: Vec<(PeerId, LinkId)>) {
        if to.is_empty() {
            return;
        }
        let inner = Arc::clone(self);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                for (peer, link) in to {
                    let generation = *inner.turn.lock();
                    let _ = inner
                        .lane
                        .deliver(&peer, ShareOp::Turn(TurnBody { link, generation }))
                        .await;
                }
            });
        }
    }

    /// Serve the item `cursor` asks for, in a task of its own.
    async fn advance(
        self: &Arc<Self>,
        from: &PeerId,
        link: LinkId,
        cursor: Cursor,
        resumed: bool,
    ) -> Result<(), ShareRefusal> {
        let op = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            let now = self.clock.now();
            let Serving { feed, holders, .. } = &mut *serving;
            let Some(held) = holders.get_mut(&link) else {
                return Err(ShareRefusal::Expired);
            };
            if held.peer != *from {
                return Err(ShareRefusal::NotAudience);
            }
            let pull = if resumed {
                held.feed.resume(feed, cursor, now)
            } else {
                held.feed.pull(feed, cursor, now)
            };
            self.settle(feed, held, pull, now).await?
        };
        if let Some(op) = op {
            self.send_later(vec![(from.clone(), op)]);
        }
        Ok(())
    }

    /// What a pull decided: the item to send, nothing yet, or a new first load.
    async fn settle(
        &self,
        feed: &mut Feed,
        held: &mut ServedHolder,
        pull: Pull,
        now: Tick,
    ) -> Result<Option<ShareOp>, ShareRefusal> {
        match pull {
            Pull::Send(op) => Ok(Some(op)),
            Pull::Wait => Ok(None),
            Pull::Invalid => Err(ShareRefusal::Malformed),
            Pull::Reset => {
                let server = self.server().ok_or(ShareRefusal::Off)?;
                let (rows, omitted) = server.share_rows().await.ok_or(ShareRefusal::Overflow)?;
                held.feed.restart(feed.snapshot(rows, omitted), now);
                let first = Cursor {
                    snapshot: held.feed.snapshot_id(),
                    seq: 0,
                };
                Ok(match held.feed.pull(feed, first, now) {
                    Pull::Send(op) => Some(op),
                    _ => None,
                })
            }
        }
    }

    /// One event of the session's bus: kept for the holders that follow it, and sent to each
    /// whose next entry it is.
    pub(super) async fn publish(self: &Arc<Self>, event: &RawEvent) {
        // Ask the issuer first, at most once a second: a grant fenced by something this daemon
        // did not do itself (a pairing revoked elsewhere, sharing turned off elsewhere) is
        // ended before the next entry goes to its holder.
        let due = {
            let mut serving = self.serving.lock().await;
            let now = self.clock.now();
            let due = !serving.holders.is_empty()
                && serving
                    .swept
                    .is_none_or(|last| last.until(now).is_none_or(|idle| idle >= SWEEP_EVERY));
            if due {
                serving.swept = Some(now);
            }
            due
        };
        if due {
            let inner = Arc::clone(self);
            let _ = self
                .with(Vec::new(), move |issuer, _, _| {
                    let (_, mut ended) = inner.live(issuer);
                    ended.extend(issuer.sweep());
                    ((), ended)
                })
                .await;
        }
        let mut serving = self.serving.lock().await;
        self.prune(&mut serving);
        if serving.holders.is_empty() {
            return;
        }
        serving.feed.publish(event);
        let now = self.clock.now();
        let Serving { feed, holders, .. } = &mut *serving;
        let mut owed = Vec::new();
        for held in holders.values_mut() {
            let pull = held.feed.poll(feed);
            if let Ok(Some(op)) = self.settle(feed, held, pull, now).await {
                owed.push((held.peer.clone(), op));
            }
        }
        drop(serving);
        self.send_later(owed);
    }

    /// Send frames from a task of their own, in order: no caller waits on the network.
    pub(super) fn send_later(self: &Arc<Self>, frames: Vec<(PeerId, ShareOp)>) {
        if frames.is_empty() {
            return;
        }
        let lane = Arc::clone(&self.lane);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                for (peer, op) in frames {
                    let _ = lane.deliver(&peer, op).await;
                }
            });
        }
    }
}

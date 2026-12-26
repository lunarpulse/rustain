//! The sender's tracking of its own attempts, shared by every way a session sends
//! (Story 27.1, slice 2d; the transport-independent half of the 26.3 sender).
//!
//! One [`AttemptTracker`] holds what a sender may observe about the messages it
//! sent: the durable begin before the first possible write, bounded tracking that
//! never drops a live uncertainty, authenticated evidence, and the horizon that
//! ends an observation as `unknown(last_confirmed)`. Attempts are keyed by
//! [`PrincipalKey`], so a paired peer and a local session are one kind of thing
//! here. The tracker does no I/O except through [`AttemptStore`] and knows no
//! transport, frame or wire type.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::domain::models::conversation_delivery::{
    AskHandle, AttemptId, AttemptRecord, ConversationItem, DeliveryIntent, DeliveryReceipt,
    GrantId, LastConfirmed, MessageId, NotSentReason, PrincipalKey, SessionIncarnation, ThreadId,
};
use crate::domain::ports::conversation_delivery::{AttemptStore, AttemptUpdate};

/// How many attempts a daemon's tracker keeps observable at once.
pub const MAX_TRACKED_ATTEMPTS: usize = 256;

#[cfg(test)]
mod tests;

/// One observable step of one attempt. Body-free.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub receipt: DeliveryReceipt,
    /// Authenticated evidence that arrived after the attempt turned `unknown`; it
    /// never rewrites the unknown.
    pub late: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub events: Vec<Observed>,
    /// Pass this as `after` to receive only newer events.
    pub next: usize,
    /// True once no later non-late receipt can follow (refused, not sent,
    /// answered, or unknown).
    pub terminal: bool,
    /// The receiver said this attempt is parked on its writer's open consent card
    /// (a typed `pending`, carried beside the negative `unavailable`). The receipt
    /// stays `unknown(last_confirmed)`; this is why. It clears when authenticated
    /// evidence arrives, and is never persisted (a restart forgets it).
    #[serde(default)]
    pub decision_pending: bool,
}

/// What an authenticated receipt claims, as the transport decoded it. Nothing here
/// is trusted until [`AttemptTracker::apply_receipt`] matches it to an attempt.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptClaim<'a> {
    pub thread: &'a ThreadId,
    pub message: &'a MessageId,
    /// The issuing (original receiving) session.
    pub from_incarnation: SessionIncarnation,
    /// The original sending session, echoed.
    pub to_incarnation: SessionIncarnation,
    /// The receiver's grant the original content was bound to, echoed. `None` for a
    /// local attempt, which has none.
    pub grant: Option<&'a GrantId>,
    pub receipt: &'a DeliveryReceipt,
}

struct Tracked {
    principal: PrincipalKey,
    /// `None` for an attempt recovered from the store: history only. Its session is
    /// gone, so no fresh evidence can ever match it.
    source: Option<SessionIncarnation>,
    destination: SessionIncarnation,
    thread: ThreadId,
    message: MessageId,
    /// The ask this attempt answers, so the host retires exactly that marker once the
    /// asker accepts the reply.
    replies_to: Option<AskHandle>,
    /// The receiver's grant this attempt was sent under; a receipt must echo it.
    grant: Option<GrantId>,
    events: Vec<Observed>,
    terminal: bool,
    /// See [`Observation::decision_pending`].
    decision_pending: bool,
}

#[derive(Default)]
struct Attempts {
    by_id: HashMap<AttemptId, Tracked>,
    order: VecDeque<AttemptId>,
}

/// The tracking half of a sender: durable intent, bounded observable state, and the
/// mapping of evidence onto the seven receipts.
pub struct AttemptTracker {
    store: Arc<dyn AttemptStore>,
    wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    reply_accepted: Arc<dyn Fn(&AskHandle) + Send + Sync>,
    attempts: parking_lot::Mutex<Attempts>,
    changed: Notify,
    max_tracked: usize,
}

impl AttemptTracker {
    /// `reply_accepted` is told, once per milestone that means the asker accepted our
    /// reply, which ask it answered. Attempts the store recovered after a crash are
    /// projected into the tracking as history (never as something fresh evidence can
    /// match).
    pub fn new(
        store: Arc<dyn AttemptStore>,
        wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        reply_accepted: Arc<dyn Fn(&AskHandle) + Send + Sync>,
        max_tracked: usize,
    ) -> Self {
        let tracker = Self {
            store,
            wall_ms,
            reply_accepted,
            attempts: parking_lot::Mutex::new(Attempts::default()),
            changed: Notify::new(),
            max_tracked: max_tracked.max(1),
        };
        tracker.recover_tracking();
        tracker
    }

    /// Project what the durable store recovered into this process's observable
    /// tracking: the newest attempts that fit, as read-only history. A recovered
    /// attempt has no session of ours any more, so it never matches new evidence.
    fn recover_tracking(&self) {
        let mut records = self.store.records();
        let skip = records.len().saturating_sub(self.max_tracked);
        let mut attempts = self.attempts.lock();
        for record in records.drain(skip..) {
            let mut events = Vec::new();
            if let Some(receipt) = record.receipt.clone() {
                events.push(Observed {
                    receipt,
                    late: false,
                });
            }
            if let Some(receipt) = record.late.clone() {
                events.push(Observed {
                    receipt,
                    late: true,
                });
            }
            let terminal = record.receipt.as_ref().is_some_and(|r| r.is_terminal());
            attempts.order.push_back(record.id.clone());
            attempts.by_id.insert(
                record.id.clone(),
                Tracked {
                    principal: record.destination.principal.key(),
                    source: None,
                    destination: record.destination.incarnation,
                    thread: record.thread.clone(),
                    message: record.message.clone(),
                    replies_to: None,
                    grant: record.destination.grant.clone(),
                    events,
                    terminal,
                    decision_pending: false,
                },
            );
        }
    }

    fn now_unix(&self) -> u64 {
        u64::try_from((self.wall_ms)()).unwrap_or(0)
    }

    /// End the observation of every attempt whose horizon has passed without a final
    /// receipt: it becomes `unknown(last_confirmed)` (never resent), which frees its
    /// tracking slot, and no later evidence is taken for it.
    fn sweep(&self, now_unix: u64) {
        for record in self.store.records() {
            let open = record.receipt.as_ref().is_none_or(|r| !r.is_terminal())
                && !record.observation_ended();
            if open && now_unix >= record.observe_until_unix_ms {
                // The observation ended: nothing is parked any more, only unknown.
                if let Some(tracked) = self.attempts.lock().by_id.get_mut(&record.id) {
                    tracked.decision_pending = false;
                }
                self.finish(&record.id, DeliveryReceipt::Unknown(LastConfirmed::Nothing));
            }
        }
    }

    /// Make room, write the durable body-free intent, and start tracking `attempt`
    /// for `horizon_ms` after now. Nothing is tracked when this fails, and the
    /// failure is a refusal before the first possible write.
    ///
    /// `admit` runs after the intent is durable and before the attempt is tracked: a
    /// failure there ends the attempt as `not sent` for that reason.
    pub fn begin(
        &self,
        attempt: &AttemptId,
        item: &ConversationItem,
        horizon_ms: u64,
        admit: impl FnOnce() -> Result<(), NotSentReason>,
    ) -> Result<(), NotSentReason> {
        let now_unix = self.now_unix();
        self.sweep(now_unix);
        let record = AttemptRecord::begin(
            attempt.clone(),
            item,
            now_unix,
            now_unix.saturating_add(horizon_ms),
        );
        {
            let mut attempts = self.attempts.lock();
            // A local session's attempt lives an hour, a paired one minutes: local sends may
            // hold at most half of the table, so that a paired send always finds the other
            // half. Past it a local send is refused as a full record is.
            if matches!(item.destination().principal.key(), PrincipalKey::Local(_)) {
                let live_local = attempts
                    .by_id
                    .iter()
                    .filter(|(id, tracked)| {
                        matches!(tracked.principal, PrincipalKey::Local(_))
                            && self
                                .store
                                .get(id)
                                .is_some_and(|record| record.is_live_uncertainty(now_unix))
                    })
                    .count();
                if live_local >= self.max_tracked / 2 {
                    return Err(NotSentReason::StoreFull);
                }
            }
            while attempts.by_id.len() >= self.max_tracked {
                // Tracking follows the durable horizon: an attempt is dropped once it
                // is resolved or its observation window has closed, never while it is
                // a live uncertainty (a queued send or an `unknown` that may still
                // hear late evidence).
                let Some(victim) = attempts.order.iter().position(|id| {
                    self.store
                        .get(id)
                        .is_none_or(|record| !record.is_live_uncertainty(now_unix))
                }) else {
                    return Err(NotSentReason::StoreFull);
                };
                if let Some(id) = attempts.order.remove(victim) {
                    attempts.by_id.remove(&id);
                }
            }
        }
        // The durable, body-free intent goes down before the first possible write.
        self.store
            .begin(&record, now_unix)
            .map_err(|error| error.not_sent())?;
        if let Err(reason) = admit() {
            self.finish(attempt, DeliveryReceipt::NotSent(reason));
            return Err(reason);
        }
        let mut attempts = self.attempts.lock();
        attempts.order.push_back(attempt.clone());
        attempts.by_id.insert(
            attempt.clone(),
            Tracked {
                principal: item.destination().principal.key(),
                source: Some(item.source_incarnation()),
                destination: item.destination().incarnation,
                thread: item.thread().clone(),
                message: item.message().clone(),
                replies_to: match item.intent() {
                    DeliveryIntent::Reply(parent) => Some(parent.clone()),
                    _ => None,
                },
                grant: item.destination().grant.clone(),
                events: Vec::new(),
                terminal: false,
                decision_pending: false,
            },
        );
        Ok(())
    }

    /// Record this side's own conclusion about an attempt (a verdict, a failure, the
    /// end of its observation): durable first, then observable.
    pub fn finish(&self, attempt: &AttemptId, receipt: DeliveryReceipt) {
        if let Ok(stored) = self.store.update(attempt, AttemptUpdate::Receipt(receipt)) {
            let ended = stored.observation_ended();
            self.publish(attempt, stored.receipt, false, ended);
        }
    }

    /// The receiver said `attempt` is parked on its writer's open consent card.
    pub fn mark_decision_pending(&self, attempt: &AttemptId) {
        if let Some(tracked) = self.attempts.lock().by_id.get_mut(attempt) {
            tracked.decision_pending = true;
        }
    }

    /// Authenticated evidence about an attempt. One ordered path: the store
    /// classifies it against the record's current state under its own
    /// serialization, and only an effective change (a first, stronger milestone) is
    /// published, as what was *stored*. A repeat, weaker evidence or anything after
    /// a final receipt is refused and changes, persists and notifies nothing.
    fn evidence(&self, attempt: &AttemptId, evidence: DeliveryReceipt) {
        // No event cap: the record admits only strictly stronger milestones (rank
        // rises; the one same-rank step is held -> queued) and one final outcome, so
        // an attempt's events are bounded by that order and a flood is all no-ops.
        let Ok(stored) = self
            .store
            .update(attempt, AttemptUpdate::Evidence(evidence))
        else {
            return;
        };
        // Evidence is the decision: it is no longer parked.
        if let Some(tracked) = self.attempts.lock().by_id.get_mut(attempt) {
            tracked.decision_pending = false;
        }
        if matches!(stored.receipt, Some(DeliveryReceipt::Unknown(_))) {
            self.publish(attempt, stored.late, true, false);
        } else {
            let ended = stored.observation_ended();
            self.publish(attempt, stored.receipt, false, ended);
        }
    }

    /// Make a stored change observable. A late event never clears the attempt's
    /// terminal state. `ended`: the record says nothing later can be learned.
    fn publish(
        &self,
        attempt: &AttemptId,
        receipt: Option<DeliveryReceipt>,
        late: bool,
        ended: bool,
    ) {
        let Some(receipt) = receipt else { return };
        let mut replies_to = None;
        {
            let mut attempts = self.attempts.lock();
            if let Some(tracked) = attempts.by_id.get_mut(attempt) {
                if !late {
                    tracked.terminal = ended
                        || receipt.is_terminal()
                        || matches!(receipt, DeliveryReceipt::Unknown(_));
                }
                if matches!(
                    receipt,
                    DeliveryReceipt::Queued
                        | DeliveryReceipt::Admitted
                        | DeliveryReceipt::Answered(_)
                ) {
                    replies_to = tracked.replies_to.clone();
                }
                tracked.events.push(Observed { receipt, late });
            }
        }
        // The asker accepted our reply: only that ask's waiting marker is retired.
        if let Some(ask) = replies_to {
            (self.reply_accepted)(&ask);
        }
        self.changed.notify_waiters();
    }

    /// Follow one attempt: events after `after`, waiting up to `wait` for news.
    /// Returns as soon as there is any, so late evidence for an attempt that is
    /// already `unknown` is observable the same way as the first receipt.
    pub async fn observe(
        &self,
        attempt: &AttemptId,
        after: usize,
        wait: Duration,
    ) -> Option<Observation> {
        let deadline = tokio::time::Instant::now() + wait;
        self.sweep(self.now_unix());
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let attempts = self.attempts.lock();
                let tracked = attempts.by_id.get(attempt)?;
                if tracked.events.len() > after {
                    return Some(Observation {
                        events: tracked.events[after.min(tracked.events.len())..].to_vec(),
                        next: tracked.events.len(),
                        terminal: tracked.terminal,
                        decision_pending: tracked.decision_pending,
                    });
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.sweep(self.now_unix());
                let attempts = self.attempts.lock();
                let tracked = attempts.by_id.get(attempt)?;
                return Some(Observation {
                    events: tracked.events[after.min(tracked.events.len())..].to_vec(),
                    next: tracked.events.len(),
                    terminal: tracked.terminal,
                    decision_pending: tracked.decision_pending,
                });
            }
        }
    }

    /// The sender record of one attempt, as the store holds it now.
    #[must_use]
    pub fn record(&self, id: &AttemptId) -> Option<AttemptRecord> {
        self.store.get(id)
    }

    /// The records of the newest attempts this process began toward a local session, newest
    /// first and at most `limit`. History recovered from an earlier process is not included.
    #[must_use]
    pub fn recent_local(&self, limit: usize) -> Vec<AttemptRecord> {
        let attempts = self.attempts.lock();
        attempts
            .order
            .iter()
            .rev()
            .filter_map(|id| {
                let tracked = attempts.by_id.get(id)?;
                (tracked.source.is_some() && matches!(tracked.principal, PrincipalKey::Local(_)))
                    .then(|| self.store.get(id))
                    .flatten()
            })
            .take(limit)
            .collect()
    }

    fn attempt_for(
        &self,
        principal: &PrincipalKey,
        thread: &ThreadId,
        message: &MessageId,
    ) -> Option<AttemptId> {
        let attempts = self.attempts.lock();
        attempts
            .order
            .iter()
            .rev()
            .find(|id| {
                attempts.by_id.get(*id).is_some_and(|t| {
                    &t.principal == principal && &t.thread == thread && &t.message == message
                })
            })
            .cloned()
    }

    /// Apply authenticated evidence from `principal` about one of our messages. It
    /// must name a message this session sent to that principal, under both
    /// incarnations and, for a paired attempt, the grant; anything else changes
    /// nothing. A receipt before the attempt is `unknown` advances it; after, it is
    /// recorded as late and never rewrites the unknown.
    pub fn apply_receipt(&self, principal: &PrincipalKey, claim: &ReceiptClaim<'_>) -> bool {
        let evidence = match claim.receipt {
            // What the receiver reports about its own mailbox. `admitted` here is the
            // receiver's claim, not evidence the sender could verify.
            DeliveryReceipt::Queued
            | DeliveryReceipt::Held(_)
            | DeliveryReceipt::Admitted
            | DeliveryReceipt::Refused(_) => claim.receipt.clone(),
            // `answered` is this side's own conclusion, minted only from a reply its
            // own mailbox matched to the ask (`note_local`); a peer cannot assert it.
            // `not sent` and `unknown` are likewise conclusions only the sender draws.
            DeliveryReceipt::Answered(_)
            | DeliveryReceipt::NotSent(_)
            | DeliveryReceipt::Unknown(_) => return false,
        };
        let Some(attempt) = self.attempt_for(principal, claim.thread, claim.message) else {
            return false;
        };
        {
            let attempts = self.attempts.lock();
            let Some(tracked) = attempts.by_id.get(&attempt) else {
                return false;
            };
            if tracked.source != Some(claim.to_incarnation)
                || tracked.destination != claim.from_incarnation
                || tracked.grant.as_ref() != claim.grant
            {
                return false;
            }
        }
        let now_unix = self.now_unix();
        // Evidence after the observation horizon is refused; the horizon itself ends
        // the observation as `unknown(last_confirmed)`.
        let expired = self
            .store
            .get(&attempt)
            .is_none_or(|record| now_unix >= record.observe_until_unix_ms);
        if expired {
            self.sweep(now_unix);
            return false;
        }
        self.evidence(&attempt, evidence);
        true
    }

    /// Record something this host itself established about a message it sent (a
    /// matched answer accepted by its own mailbox).
    pub fn note_local(
        &self,
        principal: &PrincipalKey,
        thread: &ThreadId,
        message: &MessageId,
        receipt: DeliveryReceipt,
    ) {
        let Some(attempt) = self.attempt_for(principal, thread, message) else {
            return;
        };
        // A recovered attempt is history only: its session is gone.
        let live = self
            .attempts
            .lock()
            .by_id
            .get(&attempt)
            .is_some_and(|tracked| tracked.source.is_some());
        if live {
            self.evidence(&attempt, receipt);
        }
    }
}

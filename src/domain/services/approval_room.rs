//! The room seams of the approval runtime (Story 28.5, F3 and F5): what waits for a bound
//! session, how long, and one guarded consume that a control link and a room's fallback share.
//!
//! The runtime stays the only pending table. A room fallback adds no store: it reads the same
//! records, judges the same ordinary-only rules and removes the record under the same write
//! lock, so the local writer and a remote answer race through one place and the winner alone
//! releases the existing responder.

use std::time::{Duration, Instant};

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{
    ApprovalOutcome, ApprovalRuntime, ApprovalRuntimeEvent, ApprovalSource, ConsumeRefusal,
    GuestExpect, GuestOutcome, PendingRecord, PendingReview, PermissionResolution, RequestId,
    ResolvedApproval, ReviewScope, ToolRisk, is_sender_consent,
};
use crate::domain::models::RoomPrincipal;

/// The class a wait is published under. `Ordinary` only for a call the room fallback may
/// decide; `Elevated` is every other tool call (elevated, blocked, restricted or foreign);
/// `Consent` is sender consent. The last two are visible and never answerable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    Ordinary,
    Elevated,
    Consent,
}

/// One approval that waits in a bound session: its id, class and age, and the runtime's own
/// instance number for it. No call text, no argument, no fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWait {
    pub id: RequestId,
    pub kind: WaitKind,
    /// Measured from the moment the request entered the pending table.
    pub age: Duration,
    /// The runtime's monotonic request number: the identity of this occurrence on this host.
    /// A replacement raised under the same id would carry another one.
    pub instance: u64,
}

/// The room a session is bound to, as the fallback judges a call against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomScope {
    pub principal: RoomPrincipal,
    /// The bound session's conversation id.
    pub conversation: String,
}

/// What a room fallback is offered of one pending call: the exact call, the fingerprint to
/// compare at the answer (never sent), the request's instance and whether it is decidable.
pub struct RoomCall {
    pub review: PendingReview,
    pub fp: crate::domain::models::invocation_fingerprint::InvocationFingerprint,
    pub instance: u64,
    /// Whether the room fallback may decide it. Asked again, with the same predicate, at the
    /// consume.
    pub eligible: bool,
}

/// Whose word a guarded consume rides on.
pub enum ConsumeAuthority<'a> {
    /// A control link's grant (Story 26.4): an ordinary call of the operator's own turn that is
    /// not restricted. `routed_home` is asked with the call's conversation id under the pending
    /// lock; a session whose approvals stay home is not decided by any link.
    ControlLink {
        routed_home: &'a (dyn Fn(&str) -> bool + Send + Sync),
    },
    /// The room's fallback (Story 28.5): the call of the bound session that this room's own
    /// wake raised, or the local foreground call of that session, still the occurrence the
    /// offer named. A restriction that comes only from the room's origin is the thing the
    /// fallback exists to lift for one call; taint and every other restriction stand.
    RoomFallback { scope: &'a RoomScope, instance: u64 },
}

fn kind_of(record: &PendingRecord, session: &str) -> WaitKind {
    if is_sender_consent(&record.request.tool, &record.request.source) {
        WaitKind::Consent
    } else if decidable(record, None, Some(session)) {
        WaitKind::Ordinary
    } else {
        WaitKind::Elevated
    }
}

/// Whether the room fallback may decide `record`. With a `scope` the room's principal and
/// session are matched exactly; without one (a listing, which does not know the room) any room
/// origin of the session counts, and the offer and the consume judge the principal.
fn decidable(record: &PendingRecord, scope: Option<&RoomScope>, session: Option<&str>) -> bool {
    if is_sender_consent(&record.request.tool, &record.request.source)
        || !matches!(record.request.risk, ToolRisk::Safe | ToolRisk::Standard)
        || record.tainted
    {
        return false;
    }
    let conversation = scope.map(|scope| scope.conversation.as_str()).or(session);
    let same_session = |id: &str| conversation.is_none_or(|expected| expected == id);
    match &record.request.source {
        ApprovalSource::Room {
            conversation_id,
            principal,
        } => {
            same_session(conversation_id) && scope.is_none_or(|scope| scope.principal == *principal)
        }
        // A child's call (and the launch of one) is the local writer's alone: no room's word
        // decides it (Story 26.11).
        ApprovalSource::ForegroundTurn { conversation_id } if record.request.tool != "task" => {
            same_session(conversation_id)
        }
        _ => false,
    }
}

impl ApprovalRuntime {
    /// Every approval that waits for `session`, oldest first, with its class and its age at
    /// `now`. Sender consent of the session is included as `Consent`. The listing carries no
    /// call text.
    pub async fn pending_room_waits(&self, session: &str, now: Instant) -> Vec<PendingWait> {
        let pending = self.pending.read().await;
        let mut waits: Vec<(u64, PendingWait)> = pending
            .values()
            .filter(|record| record.request.source.conversation_id() == session)
            .map(|record| {
                let kind = kind_of(record, session);
                (
                    record.seq,
                    PendingWait {
                        id: record.request.id.clone(),
                        kind,
                        age: now.saturating_duration_since(record.inserted),
                        instance: record.seq,
                    },
                )
            })
            .collect();
        waits.sort_by_key(|(seq, _)| *seq);
        waits.into_iter().map(|(_, wait)| wait).collect()
    }

    /// The pending call `id` as the room fallback is offered it, for `scope`. `None` once it is
    /// gone, when it is sender consent or when it belongs to another session.
    pub async fn room_call(&self, id: &RequestId, scope: &RoomScope) -> Option<RoomCall> {
        let pending = self.pending.read().await;
        let record = pending.get(id)?;
        if !ReviewScope::AllTools.admits(&record.request)
            || record.request.source.conversation_id() != scope.conversation
        {
            return None;
        }
        let eligible = decidable(record, Some(scope), None);
        Some(RoomCall {
            review: PendingReview {
                id: record.request.id.clone(),
                source: record.request.source.clone(),
                tool: record.request.tool.clone(),
                risk: record.request.risk,
                input: Arc::clone(&record.request.input),
            },
            fp: record.fp,
            instance: record.seq,
            eligible,
        })
    }

    /// Resolve the pending approval `id` once, if it is still what `expect` names and
    /// `authority` may decide it. One write lock covers every check and the removal; a
    /// refusal consumes nothing. The resolution counts as policy, never as the operator's own
    /// answer, and no standing grant follows from it.
    ///
    /// # Errors
    /// [`ConsumeRefusal`], with the record untouched.
    pub async fn resolve_guarded_as(
        &self,
        id: &RequestId,
        authority: &ConsumeAuthority<'_>,
        expect: &GuestExpect<'_>,
        outcome: GuestOutcome,
    ) -> Result<(), ConsumeRefusal> {
        let mut pending = self.pending.write().await;
        let record = pending.get(id).ok_or(ConsumeRefusal::Gone)?;
        if is_sender_consent(&record.request.tool, &record.request.source) {
            return Err(ConsumeRefusal::NotEligible);
        }
        if record.fp != expect.fp || record.request.risk != expect.risk {
            return Err(ConsumeRefusal::Changed);
        }
        match authority {
            ConsumeAuthority::ControlLink { routed_home } => {
                let review = PendingReview {
                    id: record.request.id.clone(),
                    source: record.request.source.clone(),
                    tool: record.request.tool.clone(),
                    risk: record.request.risk,
                    input: Arc::clone(&record.request.input),
                };
                if !super::guest_eligible(&review)
                    || record.restricted
                    || routed_home(record.request.source.conversation_id())
                {
                    return Err(ConsumeRefusal::NotEligible);
                }
            }
            ConsumeAuthority::RoomFallback { scope, instance } => {
                // The very occurrence that was offered, never a replacement under its id.
                if record.seq != *instance {
                    return Err(ConsumeRefusal::Changed);
                }
                if !decidable(record, Some(scope), None) {
                    return Err(ConsumeRefusal::NotEligible);
                }
            }
        }
        if !(expect.fence_live)() {
            return Err(ConsumeRefusal::Fenced);
        }
        let record = pending.remove(id).ok_or(ConsumeRefusal::Gone)?;
        drop(pending);
        let outcome = match outcome {
            GuestOutcome::AllowOnce => ApprovalOutcome::Once,
            GuestOutcome::Deny => {
                self.rejected_count.fetch_add(1, Ordering::Relaxed);
                ApprovalOutcome::Reject { feedback: None }
            }
        };
        let _ = record.responder.send(ResolvedApproval {
            channel: None,
            resolution: PermissionResolution::Policy,
            outcome: outcome.clone(),
            fp: record.fp,
        });
        let _ = self.events.send(ApprovalRuntimeEvent::Resolved {
            id: id.clone(),
            outcome,
        });
        Ok(())
    }
}

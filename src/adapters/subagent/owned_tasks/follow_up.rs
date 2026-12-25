//! Story 27.2 slice 3 (3A): a follow-up of an owned child.
//!
//! The owner can give a child a new request through the handle it was given. Two states
//! of the child take one:
//!
//! * **Finished** (completed, not failed, cancelled or killed): a linked successor attempt
//!   starts under the same handle and the same account. At most one successor is begun
//!   from a finished attempt.
//! * **Parked** by the operator: the *same live attempt* gets the new request. The follow-up
//!   claims the park through the child's [`ParkSlot`], which orders it against the
//!   operator's resume, a kill and a second follow-up; the child installs the request before
//!   it continues, so the old request is never dispatched on its own. At that step, and not
//!   before, the old member's obligation is superseded and the new request becomes the one
//!   the child's end answers.
//!
//! A follow-up that is refused before its effect leaves nothing behind. One whose handoff
//! cannot be proved either way is reported as uncertain and is never retried.

use super::delivery::ExecutionOutcome;
use super::*;
use crate::domain::models::conversation_delivery::MessageId;
use crate::domain::models::owned_work::WorkPermit;
use crate::infrastructure::subagent::park_slot::ClaimAnswer;

/// The id of the request a follow-up made; its answer arrives for this id.
pub type RequestId = MessageId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpError {
    Refused(OwnedRefusal),
    /// The child did not complete: only a task that completed takes a follow-up.
    Ended(MemberEnd),
    /// The child is running; only a finished or a parked one takes a follow-up.
    Busy,
    /// Another follow-up got there first.
    Taken,
    /// The handoff cannot be proved either way. Nothing is retried.
    Uncertain,
}

impl std::fmt::Display for FollowUpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::Ended(end) => write!(
                f,
                "the task {}, and only a task that completed can be followed up; its output \
                 stays readable until it expires",
                match end {
                    MemberEnd::Failed => "failed",
                    MemberEnd::Cancelled => "was cancelled",
                    MemberEnd::Abandoned => "ended without a final status",
                    MemberEnd::Completed => "completed",
                }
            ),
            Self::Busy => write!(
                f,
                "the task is still running; follow up once it has finished"
            ),
            Self::Taken => write!(f, "another follow-up of this task is already under way"),
            Self::Uncertain => write!(
                f,
                "it is not known whether the task took the new request; check it with \
                 read_task_output before sending it again"
            ),
        }
    }
}

/// A finished child a successor can be started from.
pub struct CompletedTarget {
    pub namespace: ProtectedNamespace,
    pub funding: OwnedFunding,
    pub input: Option<MemberInput>,
    pub alias: String,
    pub attempt: AgentId,
    pub spool_id: String,
}

/// A parked child whose park can be claimed.
pub struct ParkedTarget {
    handle: String,
    spool_id: String,
    description: String,
    park: Arc<ParkSlot>,
    command: mpsc::Sender<Op>,
    obligation: Obligation,
}

pub enum Target {
    Completed(CompletedTarget),
    Parked(ParkedTarget),
}

impl OwnerTasks {
    /// What the owner's follow-up of `handle` can act on, after the owner and the child's
    /// state are checked under one lock. A finished child is marked as having a successor on
    /// the way, so a second follow-up is refused until this one ends.
    pub(in crate::adapters::subagent) fn begin_follow_up(
        &self,
        call: &OwnedCall,
        handle: &str,
    ) -> Result<Target, FollowUpError> {
        let stale = FollowUpError::Refused(OwnedRefusal::Stale);
        let mut inner = self.inner.lock();
        self.sweep(&mut inner);
        if inner.closed || inner.fenced.contains(&call.owner) {
            return Err(stale);
        }
        let entry = inner.entries.get_mut(handle).ok_or(stale)?;
        if entry.owner != call.owner || entry.grant != call.grant.id {
            return Err(stale);
        }
        let funding = entry
            .funding
            .clone()
            .ok_or(FollowUpError::Refused(OwnedRefusal::Host))?;
        let EntryState::Live {
            done,
            park,
            command,
            obligation,
            ..
        } = &entry.state
        else {
            return Err(stale);
        };
        let ended = done.borrow().clone();
        let description = entry
            .input
            .as_ref()
            .map_or_else(|| "task".to_owned(), |input| input.description.clone());
        match ended {
            Some(outcome) if outcome.end == MemberEnd::Completed => {
                if entry.successor_pending {
                    return Err(FollowUpError::Taken);
                }
                entry.successor_pending = true;
                Ok(Target::Completed(CompletedTarget {
                    namespace: entry.namespace.clone(),
                    funding,
                    input: entry.input.clone(),
                    alias: entry.alias.clone(),
                    attempt: entry.attempt.clone(),
                    spool_id: entry.spool_id.clone(),
                }))
            }
            // Failed, cancelled and abandoned children are not followed up.
            Some(outcome) => Err(FollowUpError::Ended(outcome.end)),
            None if park.is_parked() => Ok(Target::Parked(ParkedTarget {
                handle: handle.to_owned(),
                spool_id: entry.spool_id.clone(),
                description,
                park: Arc::clone(park),
                command: command.clone(),
                obligation: Arc::clone(obligation),
            })),
            None => Err(FollowUpError::Busy),
        }
    }

    /// The request id of a declared follow-up member.
    pub(in crate::adapters::subagent) fn request_id(&self, key: &MemberKey) -> Option<RequestId> {
        self.deliveries.message_of(key)
    }

    /// Forget a follow-up batch whose work did not happen.
    pub(in crate::adapters::subagent) fn discard_batch(&self, key: &MemberKey) {
        self.deliveries.discard(key);
    }

    /// Register the one declared member of a follow-up, before its work starts.
    pub(in crate::adapters::subagent) fn open_follow_up(
        &self,
        owner: &OwnerKey,
        description: &str,
        lineage: LineageSet,
    ) -> Result<MemberKey, OwnedRefusal> {
        self.deliveries
            .open_batch(owner, WakeMode::Each, &[description], lineage)?
            .pop()
            .ok_or(OwnedRefusal::Host)
    }

    /// The successor of a finished child was not started: it may be asked for again.
    pub(in crate::adapters::subagent) fn abort_follow_up(&self, handle: &str) {
        if let Some(entry) = self.inner.lock().entries.get_mut(handle) {
            entry.successor_pending = false;
        }
    }

    /// Take the launched successor attempt into supervision under the child's own handle. On
    /// refusal the intact handle goes back to be cancelled and drained.
    pub(in crate::adapters::subagent) fn adopt_successor(
        &self,
        owner: &OwnerKey,
        namespace: &ProtectedNamespace,
        handle: TaskHandle,
        funding: OwnedFunding,
        note: LedgerNote,
        member: MemberKey,
        park: Arc<ParkSlot>,
    ) -> Result<(), Box<AdoptionFailure>> {
        let key = namespace.handle().as_str();
        let misplaced = handle.task_id != namespace.spool_id();
        let mut inner = self.inner.lock();
        let open = !inner.closed && !inner.fenced.contains(owner);
        let pending = inner
            .entries
            .get(key)
            .is_some_and(|entry| entry.successor_pending);
        if misplaced || !open || !pending {
            if let Some(entry) = inner.entries.get_mut(key) {
                entry.successor_pending = false;
            }
            let refusal = if misplaced {
                OwnedRefusal::Host
            } else {
                OwnedRefusal::Stale
            };
            return Err(Box::new(AdoptionFailure { handle, refusal }));
        }
        let attempt = handle.agent_id.clone();
        let live = self.start_supervision(
            handle,
            funding.clone(),
            note,
            namespace,
            Some(member),
            park,
            // The child's alias is already bound to its first attempt.
            false,
        );
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.successor_pending = false;
            entry.spool_id = namespace.spool_id().to_owned();
            entry.attempt = attempt;
            entry.namespace = namespace.clone();
            entry.funding = Some(funding);
            entry.state = live;
        }
        Ok(())
    }

    /// Give a parked child its new request. `permit` is the one unit of work the follow-up
    /// spends; it is returned only when the request provably did not reach the child.
    pub(in crate::adapters::subagent) async fn claim_parked(
        &self,
        owner: &OwnerKey,
        target: ParkedTarget,
        prompt: String,
        permit: WorkPermit,
        lineage: LineageSet,
    ) -> Result<RequestId, FollowUpError> {
        let described = format!("follow-up: {}", target.description);
        let key = match self.open_follow_up(owner, &described, lineage) {
            Ok(key) => key,
            Err(refusal) => {
                permit.refund_pre_effect();
                return Err(FollowUpError::Refused(refusal));
            }
        };
        self.deliveries.bind(&key, &target.handle, &target.spool_id);

        // The step the child runs when it takes the request over: from then on its end
        // answers the new request, and the old member is the one to be superseded.
        let superseded: Arc<parking_lot::Mutex<Option<MemberKey>>> = Arc::default(); // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: written once by the child, read once after its answer. Story 27.2.
        let on_install = {
            let (obligation, next, superseded) = (
                Arc::clone(&target.obligation),
                key.clone(),
                Arc::clone(&superseded),
            );
            Box::new(move || {
                *superseded.lock() = obligation.lock().replace(next);
            })
        };
        let answer = match target.park.claim(prompt, on_install) {
            Ok(answer) => answer,
            Err(refusal) => {
                permit.refund_pre_effect();
                self.deliveries.discard(&key);
                return Err(match refusal {
                    crate::infrastructure::subagent::park_slot::ClaimRefusal::Taken => {
                        FollowUpError::Taken
                    }
                    crate::infrastructure::subagent::park_slot::ClaimRefusal::NotParked => {
                        FollowUpError::Busy
                    }
                    crate::infrastructure::subagent::park_slot::ClaimRefusal::Closed => {
                        FollowUpError::Refused(OwnedRefusal::Stale)
                    }
                });
            }
        };
        // Wake the child. If it is gone the send fails and the claim is answered at its end;
        // if the operator's own resume gets there first it hands the claim over the same way.
        let _ = target.command.send(Op::Resume).await;
        match answer.await {
            Ok(ClaimAnswer::Installed) => {
                permit.commit();
                self.deliveries.seal(key.batch()).await;
                let old = superseded.lock().take();
                if let Some(old) = old {
                    self.deliveries
                        .finish(
                            &old,
                            ExecutionOutcome::Superseded(
                                "a follow-up gave the parked task a new request".into(),
                            ),
                        )
                        .await;
                }
                self.deliveries
                    .message_of(&key)
                    .ok_or(FollowUpError::Uncertain)
            }
            Ok(ClaimAnswer::NotInstalled) => {
                permit.refund_pre_effect();
                self.deliveries.discard(&key);
                Err(FollowUpError::Refused(OwnedRefusal::Stale))
            }
            // The child dropped the claim without answering: nothing says what it did.
            Err(_) => Err(FollowUpError::Uncertain),
        }
    }
}

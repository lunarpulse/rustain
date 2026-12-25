//! Story 27.2 slice 2 (2B): the producer of owned-child results.
//!
//! A launch call declares its members once, in order, and registers them as one batch
//! before the first child starts. Every declared member ends in exactly one way: a settled
//! child, a launch the supervisor refused, or (slice 3) a supersession while parked. The
//! batch turns those endings into groups for the owning tab's conversation queue:
//! `wake: each` gives one singleton group per finished child, `wake: all` one group of the
//! whole declared set once every member has ended. This module never calls a model and never
//! decides whether a wake happens; it submits complete groups through the host's sink and
//! reports a refusal once, by name, while the child's output stays readable by its handle.
//!
//! Host facts (a refused launch, a supersession) sit in their declared slot of a group,
//! outside every child block and with no child receipt. They never wake the parent alone.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use async_trait::async_trait;
use parking_lot::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: every critical section is a table step that never awaits. Story 27.2.

use super::{KEEP_MINUTES, MemberEnd, MemberOutcome, WakeMode};
use crate::domain::clock::Clock;
use crate::domain::models::conversation_delivery::{
    ConversationItem, DeliveryIntent, DeliveryMode, DestinationBinding, GroupError, GroupId,
    GroupMember, GroupOutcome, GroupSubmission, ItemParts, LocalAuthor, LocalPrincipal, MessageId,
    NotSentReason, Origin, OwnedGroup, RefusalReason, SupervisorFact, ThreadId, VerifiedItem,
};
use crate::domain::models::owned_work::{LineageSet, OwnedRefusal};
use crate::domain::models::tab::TabId;
use crate::domain::ports::OwnerKey;
use crate::domain::ports::conversation_delivery::SubmitError;
use crate::infrastructure::subagent::SubagentSpool;

/// The most of a child's output a result item carries; the handle reads the rest.
pub const TAIL_BYTES: usize = 8 * 1024;

/// The longest task description shown in a result's header.
const DESCRIPTION_CHARS: usize = 120;

/// Where a tab's results are delivered. The host composes one per tab: the session's own
/// receiver, scheduler and turn port. Everything here is the tab's own, never another's.
pub trait OwnedDelivery: Send + Sync {
    /// The session's own destination (its principal and current incarnation, no grant).
    fn destination(&self) -> DestinationBinding;

    /// The mailbox-clock instant, now, until which an item built now stays acceptable.
    fn horizon_ms(&self) -> u64;

    /// Submit one complete group to the tab's queue. The answer names the outcome of the
    /// group as a whole.
    fn submit(&self, group: OwnedGroup) -> Result<GroupSubmission, SubmitError>;

    /// Run `consumed`, once, when `group` leaves the tab's queue: taken into a request,
    /// refused, expired or discarded. A handle's keep-time counts from there, so a result that
    /// waited behind a busy tab is still followed up for as long as one that came at once.
    /// Asked after `submit`, also when `submit` failed. A sink that cannot tell runs it now.
    fn on_consumed(&self, _group: &OwnedGroup, consumed: Consumed) {
        consumed();
    }

    /// Tell the operator one thing in the owning tab (a named, non-fatal notice).
    fn notify(&self, notice: String);
}

/// What a sink runs when a group has left the tab's queue.
pub type Consumed = Box<dyn FnOnce() + Send>;

/// Finds the lineage a group's `lineage_ref` names, for the owner the lookup was made for.
pub type LineageLookup = Arc<dyn Fn(&str) -> Option<LineageSet> + Send + Sync>;

/// The operator's words for a group, by its id: "Background task <description> (<handle>)
/// finished, but" (the plural for a group of several), without a reason. `None` for an
/// unknown group.
pub type GroupNames = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The host's door to a tab's delivery path. Asked lazily, at the first admitted launch of an
/// owner; `None` means the host cannot deliver for that owner and the launch is refused. The
/// lookup resolves a group's `lineage_ref` when its wake starts; the names say which children
/// a group carried when its wake did not start.
#[async_trait]
pub trait OwnedTabHost: Send + Sync {
    async fn delivery(
        &self,
        owner: &OwnerKey,
        lineage: LineageLookup,
        names: GroupNames,
    ) -> Option<Arc<dyn OwnedDelivery>>;
}

/// One declared member of one registered batch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MemberKey {
    batch: String,
    index: usize,
}

impl MemberKey {
    pub fn index(&self) -> usize {
        self.index
    }

    pub(super) fn batch(&self) -> &str {
        &self.batch
    }
}

/// How a declared member ended. This is the execution outcome; whether its group was
/// queued, held or refused is delivery evidence and travels in the submission.
#[derive(Clone, Debug)]
pub enum ExecutionOutcome {
    /// The child settled.
    Finished(Arc<MemberOutcome>),
    /// The supervisor refused this member's launch after the call was admitted.
    Refused(String),
    /// A follow-up claimed the member's parked child; its old obligation ended.
    Superseded(String),
}

#[derive(Clone)]
struct Bound {
    handle: String,
    spool_id: String,
}

struct Member {
    message: MessageId,
    label: String,
    description: String,
    bound: Option<Bound>,
    result: Option<ExecutionOutcome>,
    /// Order of ending, so `each` groups leave in the order children finished.
    seq: u64,
    sent: bool,
}

struct Batch {
    owner: OwnerKey,
    principal: LocalPrincipal,
    thread: ThreadId,
    lineage_ref: String,
    wake: WakeMode,
    members: Vec<Member>,
    /// Every launch decision of the call is made; nothing leaves before this.
    sealed: bool,
    next_seq: u64,
}

/// What one outgoing group needs, copied out of the batch under the lock.
struct Outgoing {
    id: String,
    members: Vec<Snapshot>,
}

/// What every item of one flush shares.
struct ItemContext<'a> {
    destination: &'a DestinationBinding,
    principal: &'a LocalPrincipal,
    thread: &'a ThreadId,
}

struct Snapshot {
    message: MessageId,
    label: String,
    description: String,
    bound: Option<Bound>,
    result: ExecutionOutcome,
}

struct Ready {
    owner: OwnerKey,
    principal: LocalPrincipal,
    thread: ThreadId,
    lineage_ref: String,
    groups: Vec<Outgoing>,
    /// Supersessions with no group left to ride in.
    orphaned: Vec<String>,
}

/// What one owner may keep for the groups it was sent, newest last: bounded, so a long
/// session does not grow without end. Only the oldest are let go.
pub(super) const RETAINED_PER_OWNER: usize = 64;

struct Retained<T> {
    owner: OwnerKey,
    seq: u64,
    value: T,
}

#[derive(Default)]
struct State {
    batches: HashMap<String, Batch>,
    sinks: HashMap<OwnerKey, Arc<dyn OwnedDelivery>>,
    /// One principal per tab, kept across replacements of its session and every alias.
    principals: HashMap<TabId, LocalPrincipal>,
    lineages: HashMap<String, Retained<LineageSet>>,
    group_names: HashMap<String, Retained<String>>,
    next_seq: u64,
}

impl State {
    /// Keep `value` under `key` for `owner`, dropping that owner's oldest entry beyond the bound.
    fn retain<T>(
        map: &mut HashMap<String, Retained<T>>,
        seq: &mut u64,
        owner: &OwnerKey,
        key: String,
        value: T,
    ) {
        *seq += 1;
        let entry = Retained {
            owner: owner.clone(),
            seq: *seq,
            value,
        };
        map.insert(key, entry);
        let mine = map.values().filter(|kept| kept.owner == *owner).count();
        if mine > RETAINED_PER_OWNER {
            let oldest = map
                .iter()
                .filter(|(_, kept)| kept.owner == *owner)
                .min_by_key(|(_, kept)| kept.seq)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                map.remove(&oldest);
            }
        }
    }
}

pub(super) struct Deliveries {
    spool: Arc<SubagentSpool>,
    host: OnceLock<Arc<dyn OwnedTabHost>>,
    clock: Arc<dyn Clock>,
    /// By handle: the owner, and when the group that carried the child's result left the
    /// tab's queue (`None` while that group is still in it). Shared with the sink's
    /// callbacks, so it is its own table.
    released: Arc<Mutex<Released>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
    state: Mutex<State>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
}

type Released = HashMap<String, (OwnerKey, Option<Instant>)>;

fn nonce() -> String {
    format!(
        "{:012x}",
        rand_core::RngCore::next_u64(&mut rand_core::OsRng) & 0xFFFF_FFFF_FFFF
    )
}

fn fresh_principal() -> Result<LocalPrincipal, OwnedRefusal> {
    LocalPrincipal::parse(format!(
        "owned-{:016x}",
        rand_core::RngCore::next_u64(&mut rand_core::OsRng)
    ))
    .map_err(|_| OwnedRefusal::Host)
}

/// A short, safe author label for a member: the description's first words, then its place.
fn label_for(description: &str, index: usize) -> String {
    let words: String = description
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(20)
        .collect();
    let words = words.trim_matches('_');
    let words = if words.is_empty() { "task" } else { words };
    format!("{words}-{}", index + 1)
}

fn refusal_text(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::StaleIncarnation => "the session it was started in has ended",
        RefusalReason::Expired => "its delivery window had passed",
        RefusalReason::MailboxFull => "the queue was full",
        RefusalReason::Dropped => "it was dropped from the queue",
        RefusalReason::Revoked => "the session policy no longer accepts it",
        RefusalReason::NotDispatched => "the request that would have carried it never went out",
        RefusalReason::ConflictingReuse => "its message id conflicted with an earlier one",
        _ => "the queue refused it",
    }
}

fn not_sent_text(reason: NotSentReason) -> &'static str {
    match reason {
        NotSentReason::StoreUnavailable | NotSentReason::StoreFull => {
            "the delivery record could not be kept"
        }
        NotSentReason::NotAuthorized => "the session did not authorize it",
        NotSentReason::Preflight => "it failed the delivery checks",
    }
}

impl Deliveries {
    pub(super) fn new(spool: Arc<SubagentSpool>, clock: Arc<dyn Clock>) -> Self {
        Self {
            spool,
            host: OnceLock::new(),
            clock,
            released: Arc::new(Mutex::new(Released::new())), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
            state: Mutex::new(State::default()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
        }
    }

    pub(super) fn set_host(&self, host: Arc<dyn OwnedTabHost>) {
        let _ = self.host.set(host);
    }

    /// Make sure `owner` has a delivery path, asking the host once. Without a host
    /// nothing is composed and results stay readable only; with one, a host that cannot
    /// deliver for the owner refuses the launch before anything starts.
    pub(super) async fn ensure_sink(
        self: &Arc<Self>,
        owner: &OwnerKey,
    ) -> Result<(), OwnedRefusal> {
        let Some(host) = self.host.get() else {
            return Ok(());
        };
        if self.state.lock().sinks.contains_key(owner) {
            return Ok(());
        }
        let (for_lineage, holder) = (Arc::clone(self), owner.clone());
        let lineage: LineageLookup =
            Arc::new(move |reference| for_lineage.lineage_for(&holder, reference));
        let (for_names, holder) = (Arc::clone(self), owner.clone());
        let names: GroupNames = Arc::new(move |group| for_names.names_for(&holder, group));
        let sink = host
            .delivery(owner, lineage, names)
            .await
            .ok_or(OwnedRefusal::Host)?;
        self.state.lock().sinks.entry(owner.clone()).or_insert(sink);
        Ok(())
    }

    /// Register one launch call's declared members, in order, before any starts.
    pub(super) fn open_batch(
        &self,
        owner: &OwnerKey,
        wake: WakeMode,
        descriptions: &[&str],
        lineage: LineageSet,
    ) -> Result<Vec<MemberKey>, OwnedRefusal> {
        let batch = nonce();
        let thread = ThreadId::parse(format!("t-{batch}")).map_err(|_| OwnedRefusal::Host)?;
        let members = descriptions
            .iter()
            .enumerate()
            .map(|(index, description)| {
                Ok(Member {
                    message: MessageId::parse(format!("m-{batch}-{index}"))
                        .map_err(|_| OwnedRefusal::Host)?,
                    label: label_for(description, index),
                    description: description.chars().take(DESCRIPTION_CHARS).collect(),
                    bound: None,
                    result: None,
                    seq: 0,
                    sent: false,
                })
            })
            .collect::<Result<Vec<_>, OwnedRefusal>>()?;
        let mut state = self.state.lock();
        let principal = match state.principals.get(&owner.tab) {
            Some(principal) => principal.clone(),
            None => {
                let principal = fresh_principal()?;
                state.principals.insert(owner.tab, principal.clone());
                principal
            }
        };
        let keys = (0..members.len())
            .map(|index| MemberKey {
                batch: batch.clone(),
                index,
            })
            .collect();
        let lineage_ref = format!("l-{batch}");
        let state = &mut *state;
        State::retain(
            &mut state.lineages,
            &mut state.next_seq,
            owner,
            lineage_ref.clone(),
            lineage,
        );
        state.batches.insert(
            batch,
            Batch {
                owner: owner.clone(),
                principal,
                thread,
                lineage_ref,
                wake,
                members,
                sealed: false,
                next_seq: 0,
            },
        );
        Ok(keys)
    }

    /// Bind a member's author, attempt and output to the child that was adopted for it.
    pub(super) fn bind(&self, key: &MemberKey, handle: &str, spool_id: &str) {
        let mut state = self.state.lock();
        if let Some(member) = state
            .batches
            .get_mut(&key.batch)
            .and_then(|batch| batch.members.get_mut(key.index))
        {
            member.bound = Some(Bound {
                handle: handle.to_owned(),
                spool_id: spool_id.to_owned(),
            });
        }
    }

    pub(super) fn lineage_for(&self, owner: &OwnerKey, lineage_ref: &str) -> Option<LineageSet> {
        let state = self.state.lock();
        let kept = state.lineages.get(lineage_ref)?;
        (kept.owner == *owner).then(|| kept.value.clone())
    }

    /// The operator's words for the group `group` of `owner`, if it was one of its own.
    pub(super) fn names_for(&self, owner: &OwnerKey, group: &str) -> Option<String> {
        let state = self.state.lock();
        let kept = state.group_names.get(group)?;
        (kept.owner == *owner).then(|| kept.value.clone())
    }

    /// The message id of a declared member, as the request id of a follow-up.
    pub(super) fn message_of(&self, key: &MemberKey) -> Option<MessageId> {
        let state = self.state.lock();
        let batch = state.batches.get(&key.batch)?;
        Some(batch.members.get(key.index)?.message.clone())
    }

    /// How many lineages and group names are kept, for the bound's test.
    #[cfg(test)]
    pub(super) fn retained(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.lineages.len(), state.group_names.len())
    }

    /// Whether the result of the child `handle` is held back (ended, its group not yet
    /// released) and when a group carrying it was last handed to the tab.
    pub(super) fn hold_state(&self, handle: &str) -> (bool, Option<Instant>) {
        let state = self.state.lock();
        let held = state.batches.values().any(|batch| {
            batch.members.iter().any(|member| {
                member.result.is_some()
                    && !member.sent
                    && member
                        .bound
                        .as_ref()
                        .is_some_and(|bound| bound.handle == handle)
            })
        });
        let released = self.released.lock();
        match released.get(handle) {
            // Its group is still in the tab's queue: the result is not yet delivered.
            Some((_, None)) => (true, None),
            Some((_, Some(at))) => (held, Some(*at)),
            None => (held, None),
        }
    }

    /// Forget when a child's group was released: its handle is gone.
    pub(super) fn forget_release(&self, handle: &str) {
        self.released.lock().remove(handle);
    }

    /// Forget a batch registered for work that did not happen.
    pub(super) fn discard(&self, key: &MemberKey) {
        let mut state = self.state.lock();
        state.batches.remove(&key.batch);
        state.lineages.remove(&format!("l-{}", key.batch));
    }

    /// Forget everything of an owner whose session ended; nothing is delivered for it.
    pub(super) fn end_owner(&self, owner: &OwnerKey) {
        let mut state = self.state.lock();
        state.batches.retain(|_, batch| batch.owner != *owner);
        state.lineages.retain(|_, kept| kept.owner != *owner);
        state.group_names.retain(|_, kept| kept.owner != *owner);
        self.released
            .lock()
            .retain(|_, (holder, _)| holder != owner);
        state.sinks.remove(owner);
    }

    pub(super) fn end_all(&self) {
        let mut state = self.state.lock();
        state.batches.clear();
        state.lineages.clear();
        state.group_names.clear();
        self.released.lock().clear();
        state.sinks.clear();
    }

    /// Record how one member ended and, when that completes a group, submit it.
    pub(super) async fn finish(
        &self,
        key: &MemberKey,
        outcome: ExecutionOutcome,
    ) -> Option<OwnedGroup> {
        let ready = {
            let mut state = self.state.lock();
            let batch = state.batches.get_mut(&key.batch)?;
            if batch.members.get(key.index)?.result.is_some() {
                return None;
            }
            batch.next_seq += 1;
            let seq = batch.next_seq;
            let member = batch.members.get_mut(key.index)?;
            member.seq = seq;
            member.result = Some(outcome);
            Self::take_ready(&mut state, &key.batch)?
        };
        self.flush(ready).await.pop()
    }

    /// Every launch decision of the call is made: release what already ended.
    pub(super) async fn seal(&self, batch: &str) -> Vec<OwnedGroup> {
        let ready = {
            let mut state = self.state.lock();
            let Some(entry) = state.batches.get_mut(batch) else {
                return Vec::new();
            };
            entry.sealed = true;
            Self::take_ready(&mut state, batch)
        };
        match ready {
            Some(ready) => self.flush(ready).await,
            None => Vec::new(),
        }
    }

    /// The groups a sealed batch can send now, marked as sent. A batch whose members
    /// have all been sent is forgotten.
    fn take_ready(state: &mut State, batch_id: &str) -> Option<Ready> {
        let batch = state.batches.get_mut(batch_id)?;
        if !batch.sealed {
            return None;
        }
        let snapshot = |batch: &Batch, index: usize| {
            let member = &batch.members[index];
            member.result.clone().map(|result| Snapshot {
                message: member.message.clone(),
                label: member.label.clone(),
                description: member.description.clone(),
                bound: member.bound.clone(),
                result,
            })
        };
        let is_fact = |member: &Member| {
            matches!(
                member.result,
                Some(ExecutionOutcome::Refused(_) | ExecutionOutcome::Superseded(_))
            )
        };
        // Each group's id is the declared place of the child it answers.
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        match batch.wake {
            WakeMode::Each => {
                let mut finished: Vec<usize> = batch
                    .members
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| {
                        !m.sent && matches!(m.result, Some(ExecutionOutcome::Finished(_)))
                    })
                    .map(|(index, _)| index)
                    .collect();
                finished.sort_by_key(|index| batch.members[*index].seq);
                for index in finished {
                    groups.push((index, vec![index]));
                }
                // Facts ride with the first group that leaves, in their declared slots.
                if let Some((_, first)) = groups.first_mut() {
                    first.extend(
                        batch
                            .members
                            .iter()
                            .enumerate()
                            .filter(|(_, m)| !m.sent && is_fact(m))
                            .map(|(index, _)| index),
                    );
                    first.sort_unstable();
                }
            }
            WakeMode::All => {
                let whole = batch.members.iter().all(|m| m.result.is_some());
                let any_child = batch
                    .members
                    .iter()
                    .any(|m| matches!(m.result, Some(ExecutionOutcome::Finished(_))));
                if whole && any_child && batch.members.iter().any(|m| !m.sent) {
                    groups.push((0, (0..batch.members.len()).collect()));
                }
            }
        }
        let mut outgoing = Vec::new();
        for (primary, indexes) in groups {
            let members: Vec<Snapshot> = indexes
                .iter()
                .filter_map(|index| snapshot(batch, *index))
                .collect();
            for index in &indexes {
                batch.members[*index].sent = true;
            }
            let id = match batch.wake {
                WakeMode::All => format!("g-{batch_id}"),
                WakeMode::Each => format!("g-{batch_id}-{primary}"),
            };
            outgoing.push(Outgoing { id, members });
        }
        let ended = batch.members.iter().all(|m| m.result.is_some());
        let mut orphaned = Vec::new();
        if ended {
            for member in batch.members.iter_mut().filter(|m| !m.sent) {
                member.sent = true;
                if let Some(ExecutionOutcome::Superseded(reason)) = &member.result {
                    orphaned.push(format!("{}: {reason}", member.description));
                }
            }
        }
        let ready = Ready {
            owner: batch.owner.clone(),
            principal: batch.principal.clone(),
            thread: batch.thread.clone(),
            lineage_ref: batch.lineage_ref.clone(),
            groups: outgoing,
            orphaned,
        };
        if batch.members.iter().all(|m| m.sent) {
            state.batches.remove(batch_id);
        }
        (!ready.groups.is_empty() || !ready.orphaned.is_empty()).then_some(ready)
    }

    async fn flush(&self, ready: Ready) -> Vec<OwnedGroup> {
        let Ready {
            owner,
            principal,
            thread,
            lineage_ref,
            groups,
            orphaned,
        } = ready;
        let sink = self.state.lock().sinks.get(&owner).cloned();
        let Some(sink) = sink else {
            return Vec::new();
        };
        for fact in &orphaned {
            sink.notify(format!(
                "A background task's follow-up replaced its earlier result ({fact}); \
                 nothing further is queued for it."
            ));
        }
        let destination = sink.destination();
        let context = ItemContext {
            destination: &destination,
            principal: &principal,
            thread: &thread,
        };
        let mut sent = Vec::new();
        for outgoing in groups {
            let mut members = Vec::new();
            let mut carried: Vec<(String, String)> = Vec::new();
            for snapshot in &outgoing.members {
                let handle = snapshot
                    .bound
                    .as_ref()
                    .map_or("(unregistered)", |bound| bound.handle.as_str());
                match &snapshot.result {
                    ExecutionOutcome::Finished(outcome) => {
                        let (statement, text) = self.result_parts(snapshot, outcome).await;
                        let Some(item) = Self::result_item(&context, sink.as_ref(), snapshot, text)
                        else {
                            sink.notify(format!(
                                "A background task finished but its result could not be queued \
                                 as a message. Read it with read_task_output ({handle})."
                            ));
                            continue;
                        };
                        carried.push((snapshot.description.clone(), handle.to_owned()));
                        // The host's statement stands outside the child's block, in its slot.
                        members.push(GroupMember::Fact(SupervisorFact::ChildResult {
                            member: snapshot.message.clone(),
                            text: statement,
                        }));
                        members.push(GroupMember::Item(item));
                    }
                    ExecutionOutcome::Refused(reason) => {
                        members.push(GroupMember::Fact(SupervisorFact::LaunchRefused {
                            member: snapshot.message.clone(),
                            reason: reason.clone(),
                        }));
                    }
                    ExecutionOutcome::Superseded(reason) => {
                        members.push(GroupMember::Fact(SupervisorFact::SupersededWhileParked {
                            member: snapshot.message.clone(),
                            reason: reason.clone(),
                        }));
                    }
                }
            }
            let handles: Vec<&str> = carried.iter().map(|(_, handle)| handle.as_str()).collect();
            let Ok(id) = GroupId::parse(outgoing.id.clone()) else {
                continue;
            };
            let group = match OwnedGroup::new(
                id,
                destination.clone(),
                principal.clone(),
                lineage_ref.clone(),
                members,
            ) {
                Ok(group) => group,
                Err(error) => {
                    tracing::warn!(%error, "An owned result group was not well formed");
                    // A group with no item left was already told, item by item.
                    if !matches!(error, GroupError::NoItems) {
                        sink.notify(format!(
                            "Background task results could not be queued as a group. Read them \
                             with read_task_output ({}).",
                            handles.join(", ")
                        ));
                    }
                    continue;
                }
            };
            self.remember_names(&owner, &outgoing.id, &carried);
            let consumed = self.remember_release(&owner, &outgoing.members);
            let submitted = sink.submit(group.clone());
            sink.on_consumed(&group, consumed);
            let reason = match submitted {
                Ok(GroupSubmission {
                    outcome: GroupOutcome::Refused(reason),
                    ..
                }) => Some(refusal_text(reason)),
                Ok(_) => None,
                Err(SubmitError::NotSent(reason)) => Some(not_sent_text(reason)),
            };
            if let Some(reason) = reason {
                sink.notify(format!(
                    "A background task finished but did not wake the agent: {reason}. Read it \
                     with read_task_output ({}).",
                    handles.join(", ")
                ));
            }
            sent.push(group);
        }
        sent
    }

    /// A group that carried these children's results was handed to the tab: until it leaves
    /// the tab's queue the handles are kept, and `consumed` (run by the sink then) starts
    /// their keep-time.
    fn remember_release(&self, owner: &OwnerKey, members: &[Snapshot]) -> Consumed {
        let handles: Vec<String> = members
            .iter()
            .filter_map(|member| member.bound.as_ref())
            .map(|bound| bound.handle.clone())
            .collect();
        {
            let mut released = self.released.lock();
            for handle in &handles {
                released.insert(handle.clone(), (owner.clone(), None));
            }
        }
        let (released, clock, owner) = (
            Arc::clone(&self.released),
            Arc::clone(&self.clock),
            owner.clone(),
        );
        Box::new(move || {
            let now = clock.now();
            let mut released = released.lock();
            for handle in handles {
                // Only a handle still waiting for it: one forgotten meanwhile stays forgotten.
                if let Some(entry) = released.get_mut(&handle)
                    && entry.0 == owner
                {
                    entry.1 = Some(now);
                }
            }
        })
    }

    /// Keep the operator's words for a group, for a wake that does not start.
    fn remember_names(&self, owner: &OwnerKey, group: &str, carried: &[(String, String)]) {
        let named: Vec<String> = carried
            .iter()
            .map(|(description, handle)| format!("{description} ({handle})"))
            .collect();
        let text = match named.len() {
            0 => return,
            1 => format!("Background task {} finished, but", named[0]),
            _ => format!("Background tasks {} finished, but", named.join(", ")),
        };
        let mut state = self.state.lock();
        let state = &mut *state;
        State::retain(
            &mut state.group_names,
            &mut state.next_seq,
            owner,
            group.to_owned(),
            text,
        );
    }

    /// The item of one finished child. Its body is what the child wrote and nothing else.
    fn result_item(
        context: &ItemContext<'_>,
        sink: &dyn OwnedDelivery,
        snapshot: &Snapshot,
        body: String,
    ) -> Option<VerifiedItem> {
        let item = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: context.thread.clone(),
            message: snapshot.message.clone(),
            mode: DeliveryMode::Queue,
            origin: Origin::local(
                LocalAuthor::OwnedChild(snapshot.label.clone()),
                context.principal.clone(),
            ),
            source_incarnation: context.destination.incarnation,
            destination: context.destination.clone(),
            body,
        })
        .map_err(|error| tracing::warn!(%error, "An owned result was not a valid item"))
        .ok()?;
        Some(VerifiedItem {
            item,
            valid_until_ms: sink.horizon_ms(),
        })
    }

    /// What a finished child leaves: the host's statement (handle, outcome, spend and how
    /// much of the output follows) and the child's own text, the last 8 KiB of its output read
    /// directly from the spool.
    async fn result_parts(&self, snapshot: &Snapshot, outcome: &MemberOutcome) -> (String, String) {
        let handle = snapshot
            .bound
            .as_ref()
            .map_or("(unregistered)", |bound| bound.handle.as_str());
        let verb = match outcome.end {
            MemberEnd::Completed if outcome.is_error => "completed with a problem",
            MemberEnd::Completed => "completed",
            MemberEnd::Failed => "failed",
            MemberEnd::Cancelled => "was cancelled",
            MemberEnd::Abandoned => "ended without a final status",
        };
        let mut statement = format!(
            "Background task {handle} (\"{}\") {verb}. Spend: {}.",
            snapshot.description, outcome.spend
        );
        if outcome.end == MemberEnd::Completed {
            statement.push_str(&format!(
                " Follow up within {KEEP_MINUTES} minutes (task with task_id \"{handle}\" and a \
                 prompt); after that it expires."
            ));
        }
        if outcome.is_error && outcome.end == MemberEnd::Completed {
            if let Some(problem) = outcome.content.lines().next() {
                statement.push(' ');
                statement.push_str(problem);
            }
        }
        let read = match &snapshot.bound {
            Some(bound) => self.spool.read_file_tail(&bound.spool_id, TAIL_BYTES).await,
            None => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
        let none = "(no output)".to_owned();
        let text = match read {
            Ok((text, total)) if text.trim().is_empty() && total == 0 => {
                statement.push_str(" It produced no output.");
                none
            }
            Ok((text, total)) => {
                if total as usize > text.len() {
                    statement.push_str(&format!(
                        " The output below is the last {} of {total} bytes; read the rest with \
                         read_task_output task_id \"{handle}\".",
                        text.len()
                    ));
                }
                if text.trim().is_empty() { none } else { text }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                statement.push_str(" It produced no output.");
                none
            }
            Err(_) => {
                statement.push_str(&format!(
                    " Its output could not be read back now; try read_task_output task_id \
                     \"{handle}\"."
                ));
                none
            }
        };
        (statement, text)
    }
}

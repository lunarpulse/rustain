//! Story 27.2 slice 1: owned background `task` children — request shape, batch
//! admission and the supervisor that owns each child from adoption to its end.
//!
//! The supervisor takes the intact [`TaskHandle`] of a launched child before the
//! launch is acknowledged, so returning from the tool, ending a turn or starting
//! another never disconnects the child. Every child has exactly one settlement
//! task: it drains the status stream, captures an isolated change, reads the
//! output, records the alias and the ledger row, and publishes one outcome. A
//! completion that races adoption is therefore settled once, by that task.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod delivery;

pub use delivery::{
    ExecutionOutcome, LineageLookup, MemberKey, OwnedDelivery, OwnedTabHost, TAIL_BYTES,
};

use self::delivery::Deliveries;
use super::subagent_provider::{LedgerNote, Settlement};
use crate::domain::models::conversation_delivery::OwnedGroup;
use crate::domain::models::owned_work::{LineageSet, OwnedRefusal};
use crate::domain::models::{AgentId, CapabilityTokenId, NodeState, TaskHandle};
use crate::domain::ports::{OwnedCall, OwnerKey};
use crate::infrastructure::subagent::owned_funding::{OwnedFunding, SpendSummary};
use crate::infrastructure::subagent::protected_ids::{ProtectedNamespace, ScopedTaskId};

/// The most members one `all` wake can carry.
pub const WAKE_ALL_LIMIT: usize = 8;

/// How long shutdown waits for a cancelled child to settle before the
/// supervisor task is aborted (which closes its owner connection).
const DRAIN_ALLOWANCE: Duration = Duration::from_secs(30);

/// The operator's explicit allowance for background work. No composition
/// supplies one in this slice, so nothing can launch a background child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedTaskPolicy {
    /// Child launches one delegation lineage may start in total.
    pub lineage_work_limit: u32,
    /// The effective fan-out: the most members one call may declare.
    pub max_batch: usize,
    /// Automatic wakes one parent may receive; bounds an `each` batch.
    pub peer_wakes: usize,
    /// Slots one owner may hold, live or retained.
    pub max_members: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeMode {
    Each,
    All,
}

/// One declared member of a background launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInput {
    pub description: String,
    pub prompt: String,
    pub subagent_type: Option<String>,
    pub tier_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundBatch {
    pub members: Vec<MemberInput>,
    pub wake: WakeMode,
}

/// What a `task` call asks for, decided from its arguments alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRequest {
    /// The ordinary call: launch, wait, return the result.
    Blocking,
    Background(BackgroundBatch),
    /// A `task_id` in the protected namespace: addresses an owned child.
    FollowUp(String),
}

fn text<'a>(object: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
    match object.get(key) {
        Some(serde_json::Value::String(value)) if !value.is_empty() => Ok(value),
        _ => Err(format!("Missing '{key}'")),
    }
}

fn optional_text(object: &serde_json::Value, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn member(object: &serde_json::Value) -> Result<MemberInput, String> {
    Ok(MemberInput {
        description: text(object, "description")?.to_owned(),
        prompt: text(object, "prompt")?.to_owned(),
        subagent_type: optional_text(object, "subagent_type")?,
        tier_hint: optional_text(object, "tier_hint")?,
    })
}

impl TaskRequest {
    /// Classify the arguments of a `task` call. A reserved `task_id` is decided
    /// first and alone: nothing else in the call is looked at.
    pub fn parse(input: &serde_json::Value) -> Result<Self, String> {
        if let Some(task_id) = input.get("task_id").and_then(serde_json::Value::as_str)
            && ProtectedNamespace::is_reserved(task_id)
        {
            return Ok(Self::FollowUp(task_id.to_owned()));
        }
        let background = match input.get("background") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(flag)) => *flag,
            Some(_) => return Err("'background' must be true or false".into()),
        };
        let present = |key: &str| input.get(key).is_some_and(|value| !value.is_null());
        if !background {
            if present("tasks") || present("wake") {
                return Err("'tasks' and 'wake' apply only to a call with background: true".into());
            }
            return Ok(Self::Blocking);
        }
        if present("task_id") {
            return Err("a background call starts new work and cannot resume a task_id".into());
        }
        let wake = match input.get("wake") {
            None | Some(serde_json::Value::Null) => WakeMode::Each,
            Some(serde_json::Value::String(mode)) if mode == "each" => WakeMode::Each,
            Some(serde_json::Value::String(mode)) if mode == "all" => WakeMode::All,
            Some(_) => return Err("'wake' must be \"each\" or \"all\"".into()),
        };
        let members = if present("tasks") {
            if ["description", "prompt", "subagent_type", "tier_hint"]
                .iter()
                .any(|key| present(key))
            {
                return Err("give either 'tasks' or one description and prompt, not both".into());
            }
            let list = input
                .get("tasks")
                .and_then(serde_json::Value::as_array)
                .filter(|list| !list.is_empty())
                .ok_or("'tasks' must be a nonempty list")?;
            list.iter().map(member).collect::<Result<Vec<_>, _>>()?
        } else {
            vec![member(input)?]
        };
        Ok(Self::Background(BackgroundBatch { members, wake }))
    }
}

/// How an owned child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberEnd {
    Completed,
    Failed,
    Cancelled,
    /// The status stream closed with no terminal state.
    Abandoned,
}

/// The one settlement of an owned child.
#[derive(Debug, Clone)]
pub struct MemberOutcome {
    pub end: MemberEnd,
    pub is_error: bool,
    /// The output tail (or the reason there is none).
    pub content: String,
    /// The output could not be read back from the spool.
    pub output_unreadable: bool,
    pub spend: SpendSummary,
}

/// A slot reserved before any child of the batch is spawned.
pub struct MemberSlot {
    pub(super) namespace: ProtectedNamespace,
    pub(super) attempt: AgentId,
    owner: OwnerKey,
    grant: CapabilityTokenId,
    pub(super) note: LedgerNote,
    /// The declared member this slot starts, once its batch is registered.
    pub(super) member: Option<MemberKey>,
}

impl MemberSlot {
    pub fn handle(&self) -> &ScopedTaskId {
        self.namespace.handle()
    }
}

/// A refused adoption. The handle is returned intact so the caller can cancel
/// and drain the child; it is never published.
pub struct AdoptionFailure {
    pub handle: TaskHandle,
    pub refusal: OwnedRefusal,
}

enum EntryState {
    Reserved,
    Live {
        cancel: CancellationToken,
        done: watch::Receiver<Option<Arc<MemberOutcome>>>,
        task: JoinHandle<()>,
    },
}

struct Entry {
    owner: OwnerKey,
    grant: CapabilityTokenId,
    spool_id: String,
    state: EntryState,
}

impl Entry {
    fn is_reserved(&self) -> bool {
        matches!(self.state, EntryState::Reserved)
    }
}

#[derive(Default)]
struct Inner {
    /// By public handle.
    entries: HashMap<String, Entry>,
    fenced: HashSet<OwnerKey>,
    closed: bool,
}

/// The supervisor of every owned child of the process, keyed by owner.
pub struct OwnerTasks {
    policy: OwnedTaskPolicy,
    settle: Settlement,
    deliveries: Arc<Deliveries>,
    inner: parking_lot::Mutex<Inner>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: every critical section is a table step that never awaits; adopt and fence must be one step. Story 27.2.
}

fn is_terminal(state: NodeState) -> bool {
    matches!(
        state,
        NodeState::Completed | NodeState::Failed | NodeState::Cancelled
    )
}

impl OwnerTasks {
    pub(super) fn new(policy: OwnedTaskPolicy, settle: Settlement) -> Self {
        Self {
            policy,
            deliveries: Arc::new(Deliveries::new(settle.spool())),
            settle,
            inner: parking_lot::Mutex::new(Inner::default()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the field above.
        }
    }

    /// The host's door to each tab's delivery path; the first call wins.
    pub fn set_tab_host(&self, host: Arc<dyn OwnedTabHost>) {
        self.deliveries.set_host(host);
    }

    /// Make sure the owner's results have somewhere to go before anything starts.
    pub(super) async fn ensure_delivery(&self, owner: &OwnerKey) -> Result<(), OwnedRefusal> {
        self.deliveries.ensure_sink(owner).await
    }

    /// Register the declared members of one launch call, in order, before any starts.
    pub(super) fn open_batch(
        &self,
        owner: &OwnerKey,
        wake: WakeMode,
        descriptions: &[&str],
        lineage: LineageSet,
    ) -> Result<Vec<MemberKey>, OwnedRefusal> {
        self.deliveries
            .open_batch(owner, wake, descriptions, lineage)
    }

    /// Every launch decision of the call is made: release the groups that already ended.
    pub(super) async fn seal_batch(&self, member: &MemberKey) -> Vec<OwnedGroup> {
        self.deliveries.seal(member.batch()).await
    }

    /// Record how one declared member ended. A group the ending completes (a singleton for
    /// `each`, the whole declared set for `all`) is submitted to the owning tab and returned;
    /// nothing is submitted while the call is still launching, for an ended session, or when
    /// every member of a batch was refused. No model is called.
    pub async fn finish_member(
        &self,
        key: &MemberKey,
        outcome: ExecutionOutcome,
    ) -> Option<OwnedGroup> {
        self.deliveries.finish(key, outcome).await
    }

    /// The lineage a delivered group's `lineage_ref` names, for its owner only.
    pub fn lineage_for(&self, owner: &OwnerKey, lineage_ref: &str) -> Option<LineageSet> {
        self.deliveries.lineage_for(owner, lineage_ref)
    }

    pub fn policy(&self) -> &OwnedTaskPolicy {
        &self.policy
    }

    /// Refuse a batch that could not be woken for, or whose parent cannot prove
    /// delivery, before anything is registered.
    pub fn validate_batch(&self, batch: &BackgroundBatch, call: &OwnedCall) -> Result<(), String> {
        if !call.parent_route.acceptance {
            return Err(
                "Background tasks need a parent route that can prove delivery of their results; \
                 only Anthropic routes can today."
                    .into(),
            );
        }
        let count = batch.members.len();
        if count > self.policy.max_batch {
            return Err(format!(
                "A call may start at most {} background tasks; this one declares {count}.",
                self.policy.max_batch
            ));
        }
        match batch.wake {
            WakeMode::All if count > WAKE_ALL_LIMIT.min(self.policy.max_batch) => Err(format!(
                "One wake carries at most {} results; this batch declares {count}.",
                WAKE_ALL_LIMIT.min(self.policy.max_batch)
            )),
            WakeMode::Each if count > self.policy.peer_wakes => Err(format!(
                "This parent can be woken {} times; {count} separate wakes would leave results \
                 waiting. Use wake: \"all\" for one wake.",
                self.policy.peer_wakes
            )),
            _ => Ok(()),
        }
    }

    /// Reserve `notes.len()` slots for `call`'s owner, or none.
    pub(super) fn reserve_slots(
        &self,
        call: &OwnedCall,
        notes: Vec<LedgerNote>,
    ) -> Result<Vec<MemberSlot>, OwnedRefusal> {
        let mut inner = self.inner.lock();
        if inner.closed || inner.fenced.contains(&call.owner) {
            return Err(OwnedRefusal::Stale);
        }
        let held = inner
            .entries
            .values()
            .filter(|entry| entry.owner == call.owner)
            .count();
        if held + notes.len() > self.policy.max_members {
            return Err(OwnedRefusal::Capacity);
        }
        Ok(notes
            .into_iter()
            .map(|note| {
                let slot = MemberSlot {
                    namespace: ProtectedNamespace::fresh(),
                    attempt: AgentId::new(),
                    owner: call.owner.clone(),
                    grant: call.grant.id,
                    note,
                    member: None,
                };
                inner.entries.insert(
                    slot.handle().as_str().to_owned(),
                    Entry {
                        owner: slot.owner.clone(),
                        grant: slot.grant,
                        spool_id: slot.namespace.spool_id().to_owned(),
                        state: EntryState::Reserved,
                    },
                );
                slot
            })
            .collect())
    }

    /// Give back slots that never reached adoption.
    pub(super) fn release_slots<'a>(&self, slots: impl IntoIterator<Item = &'a MemberSlot>) {
        let mut inner = self.inner.lock();
        for slot in slots {
            let key = slot.handle().as_str();
            if inner.entries.get(key).is_some_and(Entry::is_reserved) {
                inner.entries.remove(key);
            }
        }
    }

    /// Take the intact handle of a launched child into supervision. On refusal
    /// nothing was started and the handle is handed back.
    pub fn adopt(
        &self,
        slot: MemberSlot,
        handle: TaskHandle,
        funding: OwnedFunding,
    ) -> Result<ScopedTaskId, Box<AdoptionFailure>> {
        let key = slot.handle().as_str();
        // Output that would not land in the protected spool is never owned.
        let misplaced =
            handle.agent_id != slot.attempt || handle.task_id != slot.namespace.spool_id();
        let mut inner = self.inner.lock();
        let open = !inner.closed && !inner.fenced.contains(&slot.owner);
        let reserved = inner.entries.get(key).is_some_and(Entry::is_reserved);
        if misplaced || !open || !reserved {
            if reserved {
                inner.entries.remove(key);
            }
            let refusal = if misplaced {
                OwnedRefusal::Host
            } else {
                OwnedRefusal::Stale
            };
            return Err(Box::new(AdoptionFailure { handle, refusal }));
        }
        let (done_tx, done_rx) = watch::channel(None);
        let cancel = handle.cancel.clone();
        // The member's author, attempt and output are bound before its child can end.
        let delivery = slot.member.map(|member| {
            self.deliveries.bind(
                &member,
                slot.namespace.handle().as_str(),
                slot.namespace.spool_id(),
            );
            (Arc::clone(&self.deliveries), member)
        });
        let task = tokio::spawn(supervise(
            self.settle.clone(),
            handle,
            funding,
            slot.note,
            slot.namespace.alias().to_owned(),
            done_tx,
            delivery,
        ));
        if let Some(entry) = inner.entries.get_mut(slot.namespace.handle().as_str()) {
            entry.state = EntryState::Live {
                cancel,
                done: done_rx,
                task,
            };
        }
        Ok(slot.namespace.handle().clone())
    }

    /// The spool id of the output of `id`, only for the owner that launched it
    /// under this grant. `id` must be the public handle exactly: the alias and
    /// the raw spool id are never served.
    pub(super) fn authorize(
        &self,
        owner: &OwnerKey,
        grant: &CapabilityTokenId,
        id: &str,
    ) -> Option<String> {
        let inner = self.inner.lock();
        let entry = inner.entries.get(id)?;
        let owned = !entry.is_reserved() && entry.owner == *owner && entry.grant == *grant;
        owned.then(|| entry.spool_id.clone())
    }

    /// Wait for the settlement of an adopted child.
    pub async fn settled(&self, handle: &str) -> Option<Arc<MemberOutcome>> {
        let mut done = match &self.inner.lock().entries.get(handle)?.state {
            EntryState::Live { done, .. } => done.clone(),
            EntryState::Reserved => return None,
        };
        let outcome = done.wait_for(Option::is_some).await.ok()?;
        outcome.clone()
    }

    /// Slots the owner holds, live or retained.
    pub fn held_by(&self, owner: &OwnerKey) -> usize {
        self.inner
            .lock()
            .entries
            .values()
            .filter(|entry| entry.owner == *owner)
            .count()
    }

    /// Fence one owner, cancel every child it owns and wait for each to settle.
    /// Idempotent; the owner's capacity is free afterwards.
    pub async fn shutdown_owner(&self, owner: &OwnerKey) {
        let victims = {
            let mut inner = self.inner.lock();
            inner.fenced.insert(owner.clone());
            // A session that is ending receives nothing more.
            self.deliveries.end_owner(owner);
            let handles: Vec<String> = inner
                .entries
                .iter()
                .filter(|(_, entry)| entry.owner == *owner)
                .map(|(handle, _)| handle.clone())
                .collect();
            handles
                .iter()
                .filter_map(|handle| inner.entries.remove(handle))
                .collect()
        };
        drain(victims).await;
    }

    /// Fence everything: no owner can launch again; every child is cancelled
    /// and settled.
    pub async fn shutdown(&self) {
        let victims = {
            let mut inner = self.inner.lock();
            inner.closed = true;
            self.deliveries.end_all();
            inner.entries.drain().map(|(_, entry)| entry).collect()
        };
        drain(victims).await;
    }
}

/// Cancel a child whose adoption was refused and wait for it to end, so it never
/// runs unowned.
pub(super) async fn cancel_and_drain(mut handle: TaskHandle) {
    handle.cancel.cancel();
    let ended = async {
        while let Some(state) = handle.status_rx.recv().await {
            if is_terminal(state) {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN_ALLOWANCE, ended).await;
}

async fn drain(victims: Vec<Entry>) {
    let live: Vec<JoinHandle<()>> = victims
        .into_iter()
        .filter_map(|entry| match entry.state {
            EntryState::Live { cancel, task, .. } => {
                cancel.cancel();
                Some(task)
            }
            EntryState::Reserved => None,
        })
        .collect();
    for task in live {
        let abort = task.abort_handle();
        if tokio::time::timeout(DRAIN_ALLOWANCE, task).await.is_err() {
            abort.abort();
        }
    }
}

/// The only consumer of an adopted child's status stream.
async fn supervise(
    settle: Settlement,
    mut handle: TaskHandle,
    funding: OwnedFunding,
    note: LedgerNote,
    alias: String,
    done: watch::Sender<Option<Arc<MemberOutcome>>>,
    delivery: Option<(Arc<Deliveries>, MemberKey)>,
) {
    let mut last_status = None;
    let mut abandoned = false;
    loop {
        match handle.status_rx.recv().await {
            Some(state) if is_terminal(state) => {
                last_status = Some(state);
                break;
            }
            Some(_) => {}
            None => {
                abandoned = true;
                break;
            }
        }
    }
    while let Ok(state) = handle.status_rx.try_recv() {
        if is_terminal(state) {
            last_status = Some(state);
        }
    }
    let terminal = settle
        .collect(
            &handle.agent_id,
            &handle.task_id,
            handle.isolation_diff_rx.take(),
            last_status,
        )
        .await;
    if let Err(error) = settle
        .bind_completed(&handle.agent_id, &handle.task_id, &alias, true)
        .await
    {
        tracing::warn!(%error, "Owned task alias was not recorded");
    }
    settle.record_usage(&note, &terminal.content).await;
    let end = match (abandoned, last_status) {
        (true, _) => MemberEnd::Abandoned,
        (_, Some(NodeState::Failed)) => MemberEnd::Failed,
        (_, Some(NodeState::Cancelled)) => MemberEnd::Cancelled,
        _ => MemberEnd::Completed,
    };
    let outcome = Arc::new(MemberOutcome {
        end,
        is_error: terminal.is_error || abandoned,
        content: terminal.content,
        output_unreadable: terminal.output_unreadable,
        spend: funding.summary(&handle.agent_id),
    });
    done.send_replace(Some(Arc::clone(&outcome)));
    if let Some((deliveries, key)) = delivery {
        deliveries
            .finish(&key, ExecutionOutcome::Finished(outcome))
            .await;
    }
}

#[cfg(test)]
mod provider_tests {
    use parking_lot::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test recorders, never held across an await. Story 27.2.
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::adapters::agent_registry::AgentRegistry;
    use crate::adapters::authority::InProcessAuthorityProvider;
    use crate::adapters::subagent::SubagentProvider;
    use crate::domain::clock::SystemClock;
    use crate::domain::errors::{ProviderError, StorageError};
    use crate::domain::models::conversation_delivery::SessionIncarnation;
    use crate::domain::models::owned_work::LineageSet;
    use crate::domain::models::usage::UsageLedgerEntry;
    use crate::domain::models::{
        AgentLaunchSpec, CapabilityId, CapabilityToken, ProvenanceTag, SubagentError, ToolResult,
    };
    use crate::domain::ports::{
        LaunchContext, LedgerReadMode, ParentRoute, ProviderInfoPort, StreamingProvider,
        SubagentRunner, UsageLedgerPort, WorkOrigin, take_launch,
    };
    use crate::domain::services::authority_ledger::AuthorityLedger;
    use crate::infrastructure::subagent::owned_funding::OwnedLaunch;
    use crate::infrastructure::subagent::{ChildBudgetPolicy, ChildSpend, NodeTree, SubagentSpool};

    use super::super::subagent_provider::LedgerNote;

    const DENIAL: &str = "That task output is not available to this caller.";

    #[derive(Clone, Copy)]
    enum Behavior {
        Complete(&'static str),
        Fail(&'static str),
        /// Runs until cancelled; the test drives its status stream.
        Hold,
        /// The runner refuses the launch before any effect.
        Refuse,
    }

    /// A runner behind the real port: it records what reaches it and plays a child.
    struct FakeRunner {
        spool: Arc<SubagentSpool>,
        behavior: Mutex<Behavior>,
        launches: AtomicUsize,
        preflights: AtomicUsize,
        prompts: Mutex<Vec<String>>,
        namespaces: Mutex<Vec<ProtectedNamespace>>,
        cancels: Mutex<Vec<CancellationToken>>,
        senders: Mutex<Vec<mpsc::Sender<NodeState>>>,
        /// Fence this owner at the next launch, as a session close would.
        fence_on_launch: Mutex<Option<(Arc<OwnerTasks>, OwnerKey)>>,
        /// Cancel this token at the next launch, as a closing session does.
        cancel_on_launch: Mutex<Option<CancellationToken>>,
    }

    #[async_trait]
    impl SubagentRunner for FakeRunner {
        async fn launch(
            &self,
            spec: AgentLaunchSpec,
            cancel: CancellationToken,
            _parent: Option<&TaskHandle>,
            agent_id: AgentId,
        ) -> Result<TaskHandle, SubagentError> {
            let n = self.launches.fetch_add(1, Ordering::SeqCst);
            if matches!(*self.behavior.lock(), Behavior::Refuse) {
                return Err(SubagentError::Internal("the runner refused".into()));
            }
            self.prompts.lock().push(spec.prompt.clone());
            let task_id = match take_launch() {
                Some(LaunchContext::Counted {
                    permit, attachment, ..
                }) => {
                    permit.commit();
                    match attachment.map(|attachment| attachment.downcast::<OwnedLaunch>()) {
                        Some(Ok(launch)) => {
                            let id = launch.namespace.spool_id().to_owned();
                            self.namespaces.lock().push(launch.namespace.clone());
                            id
                        }
                        _ => format!("plain-{n}"),
                    }
                }
                _ => format!("plain-{n}"),
            };
            if let Some((owned, owner)) = self.fence_on_launch.lock().take() {
                owned.inner.lock().fenced.insert(owner);
            }
            if let Some(token) = self.cancel_on_launch.lock().take() {
                token.cancel();
            }
            let (tx, rx) = mpsc::channel(4);
            self.cancels.lock().push(cancel.clone());
            let behavior = *self.behavior.lock();
            match behavior {
                Behavior::Complete(output) => {
                    self.spool
                        .append(&task_id, output.as_bytes())
                        .await
                        .unwrap();
                    tx.send(NodeState::Completed).await.unwrap();
                }
                Behavior::Fail(output) => {
                    self.spool
                        .append(&task_id, output.as_bytes())
                        .await
                        .unwrap();
                    tx.send(NodeState::Failed).await.unwrap();
                }
                Behavior::Hold => {
                    self.senders.lock().push(tx.clone());
                    let watched = cancel.clone();
                    tokio::spawn(async move {
                        watched.cancelled().await;
                        let _ = tx.send(NodeState::Cancelled).await;
                    });
                }
                Behavior::Refuse => {}
            }
            Ok(plain_handle(agent_id, task_id, rx, cancel))
        }

        fn preflight_owned(
            &self,
            call: &OwnedCall,
            _spec: &AgentLaunchSpec,
            _prior: Option<&(dyn std::any::Any + Send + Sync)>,
        ) -> Result<Box<dyn std::any::Any + Send>, OwnedRefusal> {
            self.preflights.fetch_add(1, Ordering::SeqCst);
            let lineage = match &call.origin {
                WorkOrigin::Operator(cell) => cell.get().cloned().ok_or(OwnedRefusal::Lineage)?,
                WorkOrigin::Result(Some(lineage)) => lineage.clone(),
                WorkOrigin::Result(None) => return Err(OwnedRefusal::Lineage),
            };
            Ok(Box::new(funding(lineage)))
        }
    }

    fn funding(lineage: LineageSet) -> OwnedFunding {
        let policy = ChildBudgetPolicy::new(Some(1_000), None, HashMap::new()).expect("a policy");
        OwnedFunding {
            spend: ChildSpend::new(&policy, None),
            deadline: None,
            lineage,
        }
    }

    fn plain_handle(
        agent_id: AgentId,
        task_id: String,
        status_rx: mpsc::Receiver<NodeState>,
        cancel: CancellationToken,
    ) -> TaskHandle {
        TaskHandle {
            agent_id,
            status_rx,
            command_tx: mpsc::channel(1).0,
            cancel,
            task_id,
            subagent_type: "fake".into(),
            spawned_at: 0,
            parent_disconnect: mpsc::unbounded_channel().0,
            yield_rx: None,
            isolation_diff_rx: None,
            effective_workspace: std::path::PathBuf::from("."),
            isolated: false,
            authority: crate::domain::models::CapabilityTokenId::root(),
            authority_token: None,
            patch_provenance: ProvenanceTag::UserOriginated,
        }
    }

    struct CountingLedger(AtomicUsize);

    #[async_trait]
    impl UsageLedgerPort for CountingLedger {
        async fn append(&self, _entry: UsageLedgerEntry) -> Result<(), StorageError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(Vec::new())
        }
        async fn read_since(
            &self,
            _: i64,
            _: LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(Vec::new())
        }
    }

    struct NoProviders;

    impl ProviderInfoPort for NoProviders {
        fn active_delegate_id(&self) -> String {
            String::new()
        }
        fn get_model(
            &self,
            _: &str,
            _: &str,
        ) -> Option<crate::domain::models::provider::ModelDescriptor> {
            None
        }
        fn get_model_provider(&self, _: &str, _: Option<&str>) -> Option<String> {
            None
        }
        fn list_providers(&self) -> Vec<crate::domain::models::provider::ProviderDescriptor> {
            Vec::new()
        }
        fn list_models_by_provider(
            &self,
            _: &str,
        ) -> Vec<crate::domain::models::provider::ModelDescriptor> {
            Vec::new()
        }
        fn get_provider(&self, _: &str) -> Option<Arc<dyn StreamingProvider>> {
            None
        }
        fn set_active_provider(&self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn now_unix(&self) -> i64 {
            0
        }
        fn today_start_unix_ms(&self) -> i64 {
            0
        }
    }

    const POLICY: OwnedTaskPolicy = OwnedTaskPolicy {
        lineage_work_limit: 8,
        max_batch: 8,
        peer_wakes: 4,
        max_members: 8,
    };

    struct Fixture {
        provider: SubagentProvider,
        runner: Arc<FakeRunner>,
        ledger: Arc<CountingLedger>,
        grant: CapabilityToken,
        dir: Option<tempfile::TempDir>,
        root: std::path::PathBuf,
    }

    impl Fixture {
        async fn new(policy: Option<OwnedTaskPolicy>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let mut fixture = Self::over(&root, policy).await;
            fixture.dir = Some(dir);
            fixture
        }

        /// A new provider (a restarted process) over the same spool directory.
        async fn over(root: &std::path::Path, policy: Option<OwnedTaskPolicy>) -> Self {
            let spool = Arc::new(SubagentSpool::new(root.join("spool")).await.unwrap());
            let runner = Arc::new(FakeRunner {
                spool: spool.clone(),
                behavior: Mutex::new(Behavior::Complete("done")),
                launches: AtomicUsize::new(0),
                preflights: AtomicUsize::new(0),
                prompts: Mutex::new(Vec::new()),
                namespaces: Mutex::new(Vec::new()),
                cancels: Mutex::new(Vec::new()),
                senders: Mutex::new(Vec::new()),
                fence_on_launch: Mutex::new(None),
                cancel_on_launch: Mutex::new(None),
            });
            let mut provider = SubagentProvider::new(
                runner.clone(),
                Arc::new(NodeTree::new()),
                Arc::new(tokio::sync::RwLock::new(AgentRegistry::new())),
                Arc::new(NoProviders),
                spool,
            );
            if let Some(policy) = policy {
                provider = provider.with_owned_policy(policy);
            }
            let ledger = Arc::new(CountingLedger(AtomicUsize::new(0)));
            provider.set_ledger(ledger.clone()).await;
            let grant = CapabilityToken::r1_root(AgentId::root());
            let authority = Arc::new(InProcessAuthorityProvider::new(Arc::new(
                AuthorityLedger::new(grant.clone(), Arc::new(SystemClock::default())),
            )));
            provider.set_authority(authority, grant.clone()).await;
            Self {
                provider,
                runner,
                ledger,
                grant,
                dir: None,
                root: root.to_path_buf(),
            }
        }

        fn behave(&self, behavior: Behavior) {
            *self.runner.behavior.lock() = behavior;
        }

        fn call(&self, tab: u64, incarnation: u8) -> OwnedCall {
            OwnedCall {
                owner: owner(tab, incarnation),
                grant: self.grant.clone(),
                restrictions: Default::default(),
                session_cancel: CancellationToken::new(),
                parent_route: ParentRoute {
                    provider_id: "anthropic".into(),
                    model: "m".into(),
                    acceptance: true,
                },
                origin: WorkOrigin::operator(),
            }
        }

        async fn run(
            &self,
            tool: &str,
            call: Option<&OwnedCall>,
            input: serde_json::Value,
        ) -> ToolResult {
            let id = CapabilityId {
                protocol: "subagent".into(),
                server: String::new(),
                tool: tool.into(),
            };
            self.provider
                .invoke_scoped(&id, input, CancellationToken::new(), call, None)
                .await
                .expect("the tool answers")
        }

        async fn read(
            &self,
            call: Option<&OwnedCall>,
            id: &str,
            range: Option<&str>,
        ) -> ToolResult {
            let mut input = json!({ "task_id": id });
            if let Some(range) = range {
                input["range"] = json!(range);
            }
            self.run("read_task_output", call, input).await
        }

        fn launches(&self) -> usize {
            self.runner.launches.load(Ordering::SeqCst)
        }

        fn owned(&self) -> &Arc<OwnerTasks> {
            self.provider.owned_tasks().expect("a policy")
        }
    }

    fn owner(tab: u64, incarnation: u8) -> OwnerKey {
        OwnerKey {
            tab,
            conversation: format!("conversation-{tab}"),
            incarnation: SessionIncarnation::from_bytes([incarnation; 16]),
        }
    }

    fn one(description: &str) -> serde_json::Value {
        json!({
            "description": description, "prompt": "work", "background": true,
            "__conversation_id": "c1"
        })
    }

    fn many(count: usize, wake: &str) -> serde_json::Value {
        let tasks: Vec<_> = (0..count)
            .map(|i| json!({ "description": format!("t{i}"), "prompt": "work" }))
            .collect();
        json!({
            "background": true, "wake": wake, "tasks": tasks, "__conversation_id": "c1"
        })
    }

    fn handles_in(content: &str) -> Vec<String> {
        content
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .filter(|line| line.starts_with("owned-h-"))
            .filter_map(|line| line.split(':').next())
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn the_owner_reads_its_protected_output_whole_and_by_range() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Complete("hello owned output"));
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        assert!(!started.is_error, "{}", started.content);
        let handle = handles_in(&started.content).remove(0);
        fx.owned().settled(&handle).await.expect("settled");

        let whole = fx.read(Some(&call), &handle, None).await;
        assert_eq!(
            (whole.is_error, whole.content.as_str()),
            (false, "hello owned output")
        );
        let head = fx.read(Some(&call), &handle, Some("0-4")).await;
        assert_eq!(head.content, "hello");
        let tail = fx.read(Some(&call), &handle, Some("6-")).await;
        assert_eq!(tail.content, "owned output");
    }

    #[tokio::test]
    async fn any_other_caller_gets_one_denial_and_nothing_runs() {
        let fx = Fixture::new(Some(POLICY)).await;
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let handle = handles_in(&started.content).remove(0);
        fx.owned().settled(&handle).await.expect("settled");
        let names = fx.runner.namespaces.lock()[0].clone();
        let ids = [
            handle.clone(),
            names.alias().to_owned(),
            names.spool_id().to_owned(),
            handle.to_uppercase(),
            "owned-h-never-issued".to_owned(),
        ];
        let other_tab = fx.call(2, 1);
        let other_incarnation = fx.call(1, 2);
        let launches = fx.launches();
        let preflights = fx.runner.preflights.load(Ordering::SeqCst);
        let ledger_rows = fx.ledger.0.load(Ordering::SeqCst);

        let outsiders = [Some(&other_tab), Some(&other_incarnation), None];
        for caller in outsiders {
            for id in &ids {
                for range in [None, Some("0-3")] {
                    let read = fx.read(caller, id, range).await;
                    assert_eq!(
                        (read.is_error, read.content.as_str()),
                        (true, DENIAL),
                        "{id}"
                    );
                }
                let task = fx
                    .run(
                        "task",
                        caller,
                        json!({"description": "d", "prompt": "p", "task_id": id}),
                    )
                    .await;
                assert_eq!(
                    (task.is_error, task.content.as_str()),
                    (true, DENIAL),
                    "{id}"
                );
            }
        }
        // The owner is served by the handle only; the alias and the raw id never.
        for id in &ids[1..] {
            let read = fx.read(Some(&call), id, None).await;
            assert_eq!(read.content, DENIAL, "{id}");
        }
        assert_eq!(fx.launches(), launches);
        assert_eq!(fx.runner.preflights.load(Ordering::SeqCst), preflights);
        assert_eq!(fx.ledger.0.load(Ordering::SeqCst), ledger_rows);
    }

    #[tokio::test]
    async fn the_owner_is_told_that_follow_up_is_not_offered_yet() {
        let fx = Fixture::new(Some(POLICY)).await;
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let handle = handles_in(&started.content).remove(0);
        let launches = fx.launches();
        let input = json!({"description": "d", "prompt": "p", "task_id": handle});
        let answer = fx.run("task", Some(&call), input).await;
        assert!(answer.is_error);
        assert_ne!(answer.content, DENIAL);
        assert_eq!(fx.launches(), launches);
    }

    #[tokio::test]
    async fn a_reserved_id_stays_denied_after_a_restart_and_never_reads_the_raw_file() {
        let fx = Fixture::new(Some(POLICY)).await;
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let handle = handles_in(&started.content).remove(0);
        fx.owned().settled(&handle).await.expect("settled");
        let spool_id = fx.runner.namespaces.lock()[0].spool_id().to_owned();
        let file = fx
            .root
            .join("spool/protected")
            .join(format!("{spool_id}.out"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "done");

        let restarted = Fixture::over(&fx.root, Some(POLICY)).await;
        let same_owner = restarted.call(1, 1);
        for id in [&handle, &spool_id] {
            let read = restarted.read(Some(&same_owner), id, None).await;
            assert_eq!(read.content, DENIAL);
        }
        let plain = Fixture::over(&fx.root, None).await;
        let read = plain.read(None, &spool_id, None).await;
        assert_eq!(read.content, DENIAL);
        assert_eq!(restarted.launches() + plain.launches(), 0);
    }

    #[tokio::test]
    async fn a_path_that_climbs_out_of_the_spool_is_refused_before_any_read() {
        let fx = Fixture::new(Some(POLICY)).await;
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let handle = handles_in(&started.content).remove(0);
        fx.owned().settled(&handle).await.expect("settled");
        let spool_id = fx.runner.namespaces.lock()[0].spool_id().to_owned();
        for id in [
            format!("../protected/{spool_id}"),
            format!("x/../protected/{spool_id}"),
            "..".to_owned(),
            String::new(),
            "a\\b".to_owned(),
        ] {
            let read = fx.read(Some(&call), &id, None).await;
            assert!(read.is_error, "{id:?}");
            assert!(
                read.content.starts_with("Invalid task id"),
                "{}",
                read.content
            );
        }
        // A traversal that starts inside the protected prefix is the same denial.
        let read = fx
            .read(Some(&call), &format!("{spool_id}/../../x"), None)
            .await;
        assert_eq!(read.content, DENIAL);
    }

    #[tokio::test]
    async fn a_completion_racing_adoption_is_settled_once() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Complete("finished before the tool returned"));
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let id = handles_in(&started.content).remove(0);
        let first = fx.owned().settled(&id).await.expect("settled");
        let second = fx.owned().settled(&id).await.expect("settled");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.end, MemberEnd::Completed);
        assert_eq!(first.content, "finished before the tool returned");
        assert_eq!(fx.ledger.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_child_is_reported_as_failed_with_its_output() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Fail("boom"));
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let id = handles_in(&started.content).remove(0);
        let failed = fx.owned().settled(&id).await.expect("settled");
        assert_eq!((failed.end, failed.is_error), (MemberEnd::Failed, true));
        assert_eq!(failed.content, "boom");
        assert!(!failed.output_unreadable);
    }

    #[tokio::test]
    async fn a_parked_child_is_not_settled_until_it_ends() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Hold);
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), one("a")).await;
        let id = handles_in(&started.content).remove(0);
        let sender = fx.runner.senders.lock()[0].clone();
        sender.send(NodeState::Suspended).await.unwrap();
        let parked = tokio::time::timeout(Duration::from_millis(50), fx.owned().settled(&id)).await;
        assert!(parked.is_err(), "a suspended child is parked, not finished");
        sender.send(NodeState::Completed).await.unwrap();
        let ended = fx.owned().settled(&id).await.expect("settled");
        assert_eq!(ended.end, MemberEnd::Completed);
    }

    #[tokio::test]
    async fn a_failed_adoption_returns_the_intact_handle() {
        let fx = Fixture::new(Some(POLICY)).await;
        let owned = fx.owned().clone();
        let call = fx.call(1, 1);
        let note = || LedgerNote {
            conversation_id: String::new(),
            routed: false,
            prompt_len: 0,
            model: "m".into(),
            tier: crate::domain::models::ModelTier::CheapAgentic,
            parent_ctx_tokens: 0,
        };
        let lineage = LineageSet::seed(4);

        // The owner is fenced between launch and adoption.
        let slot = owned.reserve_slots(&call, vec![note()]).unwrap().remove(0);
        let (_keep, rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let handle = plain_handle(
            slot.attempt.clone(),
            slot.namespace.spool_id().to_owned(),
            rx,
            cancel.clone(),
        );
        owned.shutdown_owner(&call.owner).await;
        let Err(failure) = owned.adopt(slot, handle, funding(lineage.clone())) else {
            panic!("a fenced owner adopts nothing");
        };
        assert_eq!(failure.refusal, OwnedRefusal::Stale);
        assert!(!failure.handle.cancel.is_cancelled(), "the caller decides");
        assert_eq!(owned.held_by(&call.owner), 0);

        // A handle whose output would not land in the protected spool.
        let other = fx.call(2, 1);
        let slot = owned.reserve_slots(&other, vec![note()]).unwrap().remove(0);
        let (_keep, rx) = mpsc::channel(1);
        let handle = plain_handle(slot.attempt.clone(), "elsewhere".into(), rx, cancel);
        let Err(failure) = owned.adopt(slot, handle, funding(lineage)) else {
            panic!("misplaced output is never owned");
        };
        assert_eq!(failure.refusal, OwnedRefusal::Host);
        assert_eq!(owned.held_by(&other.owner), 0);
    }

    #[tokio::test]
    async fn a_session_closing_during_launch_cancels_and_drains_the_unadopted_child() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Hold);
        let call = fx.call(1, 1);
        *fx.runner.fence_on_launch.lock() = Some((fx.owned().clone(), call.owner.clone()));
        let answer = fx.run("task", Some(&call), one("a")).await;
        assert!(answer.is_error, "{}", answer.content);
        assert!(
            handles_in(&answer.content).is_empty(),
            "no handle is published"
        );
        assert!(fx.runner.cancels.lock()[0].is_cancelled());
        assert_eq!(fx.owned().held_by(&call.owner), 0);
    }

    #[tokio::test]
    async fn shutdown_leaves_no_running_child_and_frees_capacity() {
        let policy = OwnedTaskPolicy {
            max_members: 2,
            ..POLICY
        };
        let fx = Fixture::new(Some(policy)).await;
        fx.behave(Behavior::Hold);
        let call = fx.call(1, 1);
        let bystander = fx.call(2, 1);
        let started = fx.run("task", Some(&call), many(2, "each")).await;
        assert_eq!(handles_in(&started.content).len(), 2, "{}", started.content);
        fx.run("task", Some(&bystander), one("b")).await;
        assert_eq!(fx.owned().held_by(&call.owner), 2);

        let over = fx.run("task", Some(&call), one("c")).await;
        assert!(over.is_error);
        assert_eq!(fx.launches(), 3, "the refused member never started");

        fx.provider.shutdown(&call.owner).await;
        assert_eq!(fx.owned().held_by(&call.owner), 0);
        {
            let cancels = fx.runner.cancels.lock();
            assert!(cancels[0].is_cancelled() && cancels[1].is_cancelled());
            assert!(!cancels[2].is_cancelled(), "another owner is untouched");
        }
        let after = fx.run("task", Some(&call), one("d")).await;
        assert!(after.is_error, "a fenced session starts nothing");
        assert_eq!(fx.launches(), 3);

        fx.provider.shutdown(&call.owner).await;
        fx.owned().shutdown().await;
        assert!(fx.runner.cancels.lock()[2].is_cancelled());
        assert_eq!(fx.owned().held_by(&bystander.owner), 0);
    }

    #[tokio::test]
    async fn oversized_batches_are_refused_with_zero_registrations() {
        let policy = OwnedTaskPolicy {
            max_batch: 10,
            peer_wakes: 3,
            ..POLICY
        };
        let fx = Fixture::new(Some(policy)).await;
        let call = fx.call(1, 1);
        for input in [many(9, "all"), many(4, "each"), many(11, "all")] {
            let answer = fx.run("task", Some(&call), input).await;
            assert!(answer.is_error, "{}", answer.content);
        }
        let each = fx.run("task", Some(&call), many(4, "each")).await;
        assert!(each.content.contains("wake: \"all\""), "{}", each.content);
        assert_eq!(fx.launches(), 0);
        assert_eq!(fx.runner.preflights.load(Ordering::SeqCst), 0);
        assert_eq!(fx.owned().held_by(&call.owner), 0);
        let WorkOrigin::Operator(cell) = &call.origin else {
            panic!("operator work");
        };
        assert!(cell.get().is_none(), "nothing seeded a lineage");

        // The limits themselves are admitted.
        let exactly_eight = fx.run("task", Some(&call), many(8, "all")).await;
        assert_eq!(handles_in(&exactly_eight.content).len(), 8);
    }

    #[tokio::test]
    async fn a_parent_that_cannot_prove_delivery_starts_nothing() {
        let fx = Fixture::new(Some(POLICY)).await;
        let mut call = fx.call(1, 1);
        call.parent_route.acceptance = false;
        let answer = fx.run("task", Some(&call), one("a")).await;
        assert!(answer.is_error && answer.content.contains("Anthropic"));
        assert_eq!(
            (fx.launches(), fx.runner.preflights.load(Ordering::SeqCst)),
            (0, 0)
        );
    }

    #[tokio::test]
    async fn the_lineage_limit_binds_across_calls_of_one_turn() {
        let policy = OwnedTaskPolicy {
            lineage_work_limit: 2,
            ..POLICY
        };
        let fx = Fixture::new(Some(policy)).await;
        let call = fx.call(1, 1);
        let two = fx.run("task", Some(&call), many(2, "all")).await;
        assert_eq!(handles_in(&two.content).len(), 2);
        let third = fx.run("task", Some(&call), one("c")).await;
        assert!(third.is_error, "{}", third.content);
        assert_eq!(fx.launches(), 2);
        assert_eq!(
            fx.owned().held_by(&call.owner),
            2,
            "a refused member holds no slot"
        );
    }

    #[tokio::test]
    async fn forced_background_without_a_policy_or_a_call_has_no_effect() {
        let plain = Fixture::new(None).await;
        let call = plain.call(1, 1);
        for caller in [Some(&call), None] {
            let answer = plain.run("task", caller, one("a")).await;
            assert!(answer.is_error);
        }
        assert_eq!(
            plain.launches() + plain.runner.preflights.load(Ordering::SeqCst),
            0
        );
        let WorkOrigin::Operator(cell) = &call.origin else {
            panic!("operator work");
        };
        assert!(cell.get().is_none());

        let with_policy = Fixture::new(Some(POLICY)).await;
        let answer = with_policy.run("task", None, one("a")).await;
        assert!(answer.is_error);
        assert_eq!(with_policy.launches(), 0);
    }

    #[tokio::test]
    async fn blocking_tasks_and_old_ids_work_as_before() {
        let fx = Fixture::new(Some(POLICY)).await;
        fx.behave(Behavior::Complete("first"));
        let input = json!({"description": "d", "prompt": "p1", "task_id": "alias-1"});
        let first = fx.run("task", None, input).await;
        assert_eq!((first.is_error, first.content.as_str()), (false, "first"));
        // The ordinary spool id still reads, whole and by range.
        let whole = fx.read(None, "plain-0", None).await;
        assert_eq!(whole.content, "first");
        let part = fx.read(None, "plain-0", Some("1-2")).await;
        assert_eq!(part.content, "ir");
        // Resume by the old alias inherits the predecessor transcript.
        fx.behave(Behavior::Complete("second"));
        let input = json!({"description": "d", "prompt": "p2", "task_id": "alias-1"});
        let second = fx.run("task", None, input).await;
        assert_eq!(second.content, "second");
        let resumed = fx.runner.prompts.lock()[1].clone();
        assert!(
            resumed.contains("<predecessor-transcript>\nfirst"),
            "{resumed}"
        );
        assert!(resumed.contains("p2"));
        // A call carrying an owned context on operator work stays ordinary.
        let call = fx.call(1, 1);
        let input = json!({"description": "d", "prompt": "p3"});
        let third = fx.run("task", Some(&call), input).await;
        assert_eq!(third.content, "second");
    }

    #[tokio::test]
    async fn work_driven_by_a_result_is_counted_even_when_it_blocks() {
        let fx = Fixture::new(Some(POLICY)).await;
        let mut call = fx.call(1, 1);
        call.origin = WorkOrigin::Result(None);
        let input = json!({"description": "d", "prompt": "p"});
        let refused = fx.run("task", Some(&call), input.clone()).await;
        assert!(refused.is_error);
        assert_eq!(fx.launches(), 0);

        call.origin = WorkOrigin::Result(Some(LineageSet::seed(1)));
        assert!(!fx.run("task", Some(&call), input.clone()).await.is_error);
        let spent = fx.run("task", Some(&call), input).await;
        assert!(spent.is_error, "the lineage had one unit");
        assert_eq!(fx.launches(), 1);
    }

    #[tokio::test]
    async fn a_blocking_task_inside_counted_work_spends_its_lineage() {
        let fx = Fixture::new(Some(POLICY)).await;
        let origin = WorkOrigin::Result(Some(LineageSet::seed(1)));
        let input = json!({"description": "d", "prompt": "p"});
        let first = crate::domain::ports::LAUNCH_ORIGIN
            .scope(origin.clone(), fx.run("task", None, input.clone()))
            .await;
        assert!(!first.is_error, "{}", first.content);
        let second = crate::domain::ports::LAUNCH_ORIGIN
            .scope(origin, fx.run("task", None, input.clone()))
            .await;
        assert!(second.is_error, "the lineage had one unit");
        assert_eq!(fx.launches(), 1);
        // Outside any counted work the same call is the ordinary launch it always was.
        assert!(!fx.run("task", None, input).await.is_error);
    }

    // ---- Story 27.2 slice 2 (2B): delivery ----------------------------------------------

    use crate::domain::models::conversation_delivery::{
        DestinationBinding, GroupMember, GroupOutcome, GroupSubmission, HeldReason, LocalPrincipal,
        NotSentReason, OwnedGroup, Principal, RefusalReason, SupervisorFact,
    };
    use crate::domain::ports::conversation_delivery::SubmitError;

    /// The tab's delivery path: it records groups and notices, and answers as told.
    struct FakeSink {
        destination: DestinationBinding,
        submitted: Mutex<Vec<OwnedGroup>>,
        notices: Mutex<Vec<String>>,
        verdict: Mutex<Result<GroupOutcome, SubmitError>>,
        /// Submissions and notices so far.
        events: tokio::sync::watch::Sender<usize>,
    }

    impl FakeSink {
        fn new(incarnation: u8) -> Arc<Self> {
            Arc::new(Self {
                destination: DestinationBinding {
                    principal: Principal::Local(
                        LocalPrincipal::parse("session-test").expect("a session principal"),
                    ),
                    incarnation: SessionIncarnation::from_bytes([incarnation; 16]),
                    grant: None,
                },
                submitted: Mutex::new(Vec::new()),
                notices: Mutex::new(Vec::new()),
                verdict: Mutex::new(Ok(GroupOutcome::Queued)),
                events: tokio::sync::watch::channel(0).0,
            })
        }

        fn answer(&self, verdict: Result<GroupOutcome, SubmitError>) {
            *self.verdict.lock() = verdict;
        }

        /// Wait until `count` submissions and notices have happened.
        async fn events(&self, count: usize) {
            self.events
                .subscribe()
                .wait_for(|seen| *seen >= count)
                .await
                .expect("the sink is alive");
        }

        fn groups(&self) -> Vec<OwnedGroup> {
            self.submitted.lock().clone()
        }
    }

    impl OwnedDelivery for FakeSink {
        fn destination(&self) -> DestinationBinding {
            self.destination.clone()
        }
        fn horizon_ms(&self) -> u64 {
            3_600_000
        }
        fn submit(&self, group: OwnedGroup) -> Result<GroupSubmission, SubmitError> {
            let id = group.id.clone();
            self.submitted.lock().push(group);
            self.events.send_modify(|seen| *seen += 1);
            self.verdict.lock().clone().map(|outcome| GroupSubmission {
                group: id,
                outcome,
                items: Vec::new(),
            })
        }
        fn notify(&self, text: String) {
            self.notices.lock().push(text);
            self.events.send_modify(|seen| *seen += 1);
        }
    }

    /// The host: one sink for every owner, or none.
    struct FakeHost {
        sink: Option<Arc<FakeSink>>,
        asked: AtomicUsize,
        lookup: Mutex<Option<LineageLookup>>,
    }

    #[async_trait]
    impl OwnedTabHost for FakeHost {
        async fn delivery(
            &self,
            _owner: &OwnerKey,
            lineage: LineageLookup,
        ) -> Option<Arc<dyn OwnedDelivery>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            *self.lookup.lock() = Some(lineage);
            self.sink
                .clone()
                .map(|sink| -> Arc<dyn OwnedDelivery> { sink })
        }
    }

    impl Fixture {
        fn attach(&self, sink: Option<Arc<FakeSink>>) -> Arc<FakeHost> {
            let host = Arc::new(FakeHost {
                sink,
                asked: AtomicUsize::new(0),
                lookup: Mutex::new(None),
            });
            self.provider.set_tab_host(host.clone());
            host
        }

        /// End the child launched at `index`, as a child would: output, then Completed.
        async fn end_child(&self, index: usize, output: &str) {
            let spool_id = self.runner.namespaces.lock()[index].spool_id().to_owned();
            self.runner
                .spool
                .append(&spool_id, output.as_bytes())
                .await
                .unwrap();
            let sender = self.runner.senders.lock()[index].clone();
            sender.send(NodeState::Completed).await.unwrap();
        }
    }

    fn outcome(end: MemberEnd, content: &str) -> ExecutionOutcome {
        ExecutionOutcome::Finished(Arc::new(MemberOutcome {
            end,
            is_error: end != MemberEnd::Completed,
            content: content.into(),
            output_unreadable: false,
            spend: SpendSummary {
                child: "child".into(),
                attempt: "attempt".into(),
                tokens: None,
                cost: None,
            },
        }))
    }

    fn body_of(group: &OwnedGroup, index: usize) -> String {
        group
            .items()
            .nth(index)
            .expect("an item")
            .item
            .body()
            .to_owned()
    }

    fn messages(group: &OwnedGroup) -> Vec<String> {
        group
            .members
            .iter()
            .map(|member| match member {
                GroupMember::Item(item) => item.item.message().as_str().to_owned(),
                GroupMember::Fact(fact) => fact.member().as_str().to_owned(),
            })
            .collect()
    }

    /// A tab with a delivery path, and the batch a launch call would have registered.
    async fn registered(
        fx: &Fixture,
        sink: &Arc<FakeSink>,
        owner: &OwnerKey,
        wake: WakeMode,
        count: usize,
    ) -> Vec<MemberKey> {
        fx.attach(Some(sink.clone()));
        fx.owned().ensure_delivery(owner).await.expect("a path");
        let names: Vec<String> = (0..count).map(|i| format!("task {i}")).collect();
        let descriptions: Vec<&str> = names.iter().map(String::as_str).collect();
        fx.owned()
            .open_batch(owner, wake, &descriptions, LineageSet::seed(4))
            .expect("a batch")
    }

    #[tokio::test]
    async fn each_sends_one_singleton_per_finished_child_in_the_order_they_finish() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 3).await;
        let owned = fx.owned();

        // Nothing leaves while the call is still launching.
        assert!(
            owned
                .finish_member(&keys[2], outcome(MemberEnd::Completed, ""))
                .await
                .is_none()
        );
        let at_seal = owned.seal_batch(&keys[0]).await;
        assert_eq!(
            at_seal.len(),
            1,
            "the child that already ended is released at the seal"
        );
        assert_eq!(messages(&at_seal[0]), [messages_of(&keys[2], &at_seal[0])]);
        let first = owned
            .finish_member(&keys[0], outcome(MemberEnd::Failed, ""))
            .await;
        let second = owned
            .finish_member(&keys[1], outcome(MemberEnd::Cancelled, ""))
            .await;
        let groups = sink.groups();
        assert_eq!(groups.len(), 3);
        assert!(groups.iter().all(|group| group.members.len() == 1));
        assert_eq!(first.map(|group| group.id), Some(groups[1].id.clone()));
        assert_eq!(second.map(|group| group.id), Some(groups[2].id.clone()));
        let ids: std::collections::HashSet<_> = groups.iter().map(|g| g.id.clone()).collect();
        assert_eq!(ids.len(), 3, "every group has its own id");
        assert!(body_of(&groups[1], 0).contains("failed"));
        assert!(body_of(&groups[2], 0).contains("was cancelled"));
        let principals: std::collections::HashSet<_> =
            groups.iter().map(|g| g.principal.clone()).collect();
        assert_eq!(principals.len(), 1);
        assert!(groups[0].principal.is_owned());
        // A repeated ending changes nothing.
        let again = owned
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await;
        assert!(again.is_none() && sink.groups().len() == 3);
    }

    /// The message id the declared member at `key` carries, read off a sibling's id.
    fn messages_of(key: &MemberKey, sibling: &OwnedGroup) -> String {
        let id = messages(sibling).remove(0);
        let stem = id.rsplit_once('-').expect("m-<batch>-<index>").0;
        format!("{stem}-{}", key.index())
    }

    #[tokio::test]
    async fn all_sends_one_group_of_the_whole_declared_set_when_the_last_member_ends() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::All, 3).await;
        let owned = fx.owned();
        assert!(owned.seal_batch(&keys[0]).await.is_empty());
        for index in [2, 0] {
            assert!(
                owned
                    .finish_member(&keys[index], outcome(MemberEnd::Completed, ""))
                    .await
                    .is_none()
            );
        }
        assert!(
            sink.groups().is_empty(),
            "two of three declared members ended"
        );
        let group = owned
            .finish_member(&keys[1], outcome(MemberEnd::Failed, ""))
            .await
            .expect("the last member completes the group");
        assert_eq!(sink.groups().len(), 1);
        let expected: Vec<String> = keys.iter().map(|key| messages_of(key, &group)).collect();
        assert_eq!(
            messages(&group),
            expected,
            "declared order, not finishing order"
        );
        assert!(body_of(&group, 1).contains("failed"));
    }

    #[tokio::test]
    async fn a_refusal_rides_in_its_declared_slot_and_never_wakes_alone() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);

        // each: the fact of the refused member B leaves with A's result.
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 2).await;
        let owned = fx.owned();
        owned
            .finish_member(&keys[1], ExecutionOutcome::Refused("no slot left".into()))
            .await;
        owned
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await;
        assert!(sink.groups().is_empty(), "still launching");
        let sent = owned.seal_batch(&keys[0]).await;
        assert_eq!(sent.len(), 1);
        let members = &sent[0].members;
        assert!(matches!(members[0], GroupMember::Item(_)));
        let GroupMember::Fact(SupervisorFact::LaunchRefused { member, reason }) = &members[1]
        else {
            panic!("B's refusal is a host fact in its slot");
        };
        assert_eq!(member.as_str(), messages_of(&keys[1], &sent[0]));
        assert_eq!(reason, "no slot left");

        // all: the fact is part of the one group.
        let keys = registered(&fx, &sink, &owner, WakeMode::All, 2).await;
        owned.seal_batch(&keys[0]).await;
        owned
            .finish_member(&keys[1], ExecutionOutcome::Refused("no slot left".into()))
            .await;
        let group = owned
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await
            .expect("one group");
        assert!(matches!(group.members[1], GroupMember::Fact(_)));

        // Every member refused: nothing is submitted and nothing is kept.
        let before = sink.groups().len();
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 2).await;
        for key in &keys {
            owned
                .finish_member(key, ExecutionOutcome::Refused("no".into()))
                .await;
        }
        assert!(owned.seal_batch(&keys[0]).await.is_empty());
        assert_eq!(sink.groups().len(), before);
        assert!(sink.notices.lock().is_empty());
    }

    #[tokio::test]
    async fn a_superseded_member_with_nothing_to_ride_with_is_named_once() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 1).await;
        fx.owned().seal_batch(&keys[0]).await;
        fx.owned()
            .finish_member(&keys[0], ExecutionOutcome::Superseded("claimed".into()))
            .await;
        assert!(sink.groups().is_empty());
        assert_eq!(sink.notices.lock().len(), 1);
    }

    #[tokio::test]
    async fn a_refused_delivery_leaves_the_scoped_read_and_one_named_notice() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        fx.attach(Some(sink.clone()));
        fx.behave(Behavior::Complete("the child's full answer"));
        let call = fx.call(1, 1);
        sink.answer(Ok(GroupOutcome::Refused(RefusalReason::MailboxFull)));
        let started = fx.run("task", Some(&call), one("a")).await;
        let handle = handles_in(&started.content).remove(0);
        sink.events(2).await;
        let notices = sink.notices.lock().clone();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("queue was full") && notices[0].contains(&handle));
        let read = fx.read(Some(&call), &handle, None).await;
        assert_eq!(read.content, "the child's full answer");

        // A submission that could not be sent says why, once.
        sink.answer(Err(SubmitError::NotSent(NotSentReason::NotAuthorized)));
        let started = fx.run("task", Some(&call), one("b")).await;
        let second = handles_in(&started.content).remove(0);
        sink.events(4).await;
        let notices = sink.notices.lock().clone();
        assert_eq!(notices.len(), 2);
        assert!(notices[1].contains("authorize") && notices[1].contains(&second));
    }

    #[tokio::test]
    async fn a_held_or_queued_group_needs_no_notice() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 2).await;
        fx.owned().seal_batch(&keys[0]).await;
        fx.owned()
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await;
        sink.answer(Ok(GroupOutcome::Held(HeldReason::ColdStart)));
        fx.owned()
            .finish_member(&keys[1], outcome(MemberEnd::Completed, ""))
            .await;
        assert_eq!(sink.groups().len(), 2);
        assert!(sink.notices.lock().is_empty());
    }

    #[tokio::test]
    async fn the_result_carries_the_last_8_kib_read_from_the_spool_and_the_handle() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 2).await;
        let owned = fx.owned();
        // 30000 bytes of a 3-byte character: the 8192-byte cut falls inside one.
        let spool = fx.runner.spool.clone();
        for (index, text) in [(0, "€".repeat(10_000)), (1, "hello".to_owned())] {
            let spool_id = format!("owned-s-test{index}");
            spool.append(&spool_id, text.as_bytes()).await.unwrap();
            owned
                .deliveries
                .bind(&keys[index], &format!("owned-h-test{index}"), &spool_id);
        }
        owned.seal_batch(&keys[0]).await;
        owned
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await;
        owned
            .finish_member(&keys[1], outcome(MemberEnd::Completed, ""))
            .await;
        let groups = sink.groups();
        let big = body_of(&groups[0], 0);
        assert!(big.contains("the last 8190 of 30000 bytes"), "{big}");
        assert!(big.contains("owned-h-test0"));
        assert!(
            !big.contains('\u{FFFD}'),
            "the cut starts on a character boundary"
        );
        let (_, tail) = big
            .split_once("):\n")
            .expect("the output follows its header");
        assert_eq!(tail, "€".repeat(2_730));
        assert!(big.len() < 9 * 1024, "bounded however long the output is");
        let small = body_of(&groups[1], 0);
        assert!(small.contains("Output (5 bytes):\nhello"), "{small}");
    }

    #[tokio::test]
    async fn one_principal_per_tab_survives_replacement_and_differs_between_tabs() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let mut seen = Vec::new();
        for owner in [owner(1, 1), owner(1, 2), owner(2, 1)] {
            let keys = registered(&fx, &sink, &owner, WakeMode::Each, 1).await;
            fx.owned().seal_batch(&keys[0]).await;
            let group = fx
                .owned()
                .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
                .await
                .expect("a group");
            seen.push(group.principal);
        }
        assert_eq!(
            seen[0], seen[1],
            "a replaced session keeps its tab's principal"
        );
        assert_ne!(seen[0], seen[2]);
        assert!(seen.iter().all(|p| p.is_owned() && !p.is_session()));
    }

    #[tokio::test]
    async fn a_session_that_ended_receives_nothing() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let owner = owner(1, 1);
        let keys = registered(&fx, &sink, &owner, WakeMode::Each, 1).await;
        fx.owned().seal_batch(&keys[0]).await;
        fx.owned().shutdown_owner(&owner).await;
        let late = fx
            .owned()
            .finish_member(&keys[0], outcome(MemberEnd::Cancelled, ""))
            .await;
        assert!(late.is_none() && sink.groups().is_empty());
    }

    #[tokio::test]
    async fn the_lineage_of_a_group_is_found_by_its_owner_only() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let (mine, stranger) = (owner(1, 1), owner(2, 1));
        let keys = registered(&fx, &sink, &mine, WakeMode::Each, 1).await;
        fx.owned().seal_batch(&keys[0]).await;
        let group = fx
            .owned()
            .finish_member(&keys[0], outcome(MemberEnd::Completed, ""))
            .await
            .expect("a group");
        let found = fx.owned().lineage_for(&mine, &group.lineage_ref);
        assert_eq!(found.map(|lineage| lineage.remaining()), Some(4));
        assert!(
            fx.owned()
                .lineage_for(&stranger, &group.lineage_ref)
                .is_none()
        );
        assert!(fx.owned().lineage_for(&mine, "l-unknown").is_none());
    }

    #[tokio::test]
    async fn a_launch_delivers_each_child_once_through_the_real_provider() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let host = fx.attach(Some(sink.clone()));
        fx.behave(Behavior::Hold);
        let call = fx.call(1, 1);
        let started = fx.run("task", Some(&call), many(2, "each")).await;
        let handles = handles_in(&started.content);
        assert_eq!(host.asked.load(Ordering::SeqCst), 1);
        fx.end_child(1, "second output").await;
        sink.events(1).await;
        fx.end_child(0, "first output").await;
        sink.events(2).await;
        let groups = sink.groups();
        assert!(body_of(&groups[0], 0).contains("second output"));
        assert!(body_of(&groups[0], 0).contains(&handles[1]));
        assert!(body_of(&groups[1], 0).contains("first output"));
        assert!(body_of(&groups[1], 0).contains(&handles[0]));
        assert_eq!(groups[0].principal, groups[1].principal);

        // A second call of the same session does not ask the host again.
        fx.run("task", Some(&call), one("c")).await;
        assert_eq!(host.asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_member_refused_after_a_sibling_started_is_told_with_the_siblings_result() {
        for wake in ["each", "all"] {
            let fx = Fixture::new(Some(POLICY)).await;
            let sink = FakeSink::new(1);
            fx.attach(Some(sink.clone()));
            fx.behave(Behavior::Complete("a's output"));
            let call = fx.call(1, 1);
            *fx.runner.cancel_on_launch.lock() = Some(call.session_cancel.clone());
            let started = fx.run("task", Some(&call), many(2, wake)).await;
            assert_eq!(handles_in(&started.content).len(), 1, "{}", started.content);
            sink.events(1).await;
            let groups = sink.groups();
            assert_eq!(groups.len(), 1, "{wake}");
            assert!(matches!(groups[0].members[0], GroupMember::Item(_)));
            assert!(
                matches!(
                    &groups[0].members[1],
                    GroupMember::Fact(SupervisorFact::LaunchRefused { reason, .. })
                        if reason.contains("cancelled")
                ),
                "{wake}"
            );
        }
    }

    #[tokio::test]
    async fn a_call_whose_every_member_is_refused_wakes_nobody() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        fx.attach(Some(sink.clone()));
        fx.behave(Behavior::Refuse);
        let call = fx.call(1, 1);
        let answer = fx.run("task", Some(&call), many(2, "each")).await;
        assert!(answer.is_error, "{}", answer.content);
        assert!(sink.groups().is_empty() && sink.notices.lock().is_empty());
        assert_eq!(fx.owned().held_by(&call.owner), 0);
    }

    #[tokio::test]
    async fn a_host_that_cannot_deliver_refuses_the_launch_before_anything_starts() {
        let fx = Fixture::new(Some(POLICY)).await;
        let host = fx.attach(None);
        let call = fx.call(1, 1);
        let answer = fx.run("task", Some(&call), one("a")).await;
        assert!(answer.is_error, "{}", answer.content);
        assert_eq!(host.asked.load(Ordering::SeqCst), 1);
        assert_eq!(
            (fx.launches(), fx.runner.preflights.load(Ordering::SeqCst)),
            (0, 0)
        );
        assert_eq!(fx.owned().held_by(&call.owner), 0);
    }

    #[tokio::test]
    async fn the_lookup_given_to_the_host_resolves_the_lineage_of_a_delivered_group() {
        let fx = Fixture::new(Some(POLICY)).await;
        let sink = FakeSink::new(1);
        let host = fx.attach(Some(sink.clone()));
        let call = fx.call(1, 1);
        fx.run("task", Some(&call), one("a")).await;
        sink.events(1).await;
        let group = sink.groups().remove(0);
        let lookup = host.lookup.lock().clone().expect("the host was asked");
        let lineage = lookup(&group.lineage_ref).expect("the lineage of the call");
        assert_eq!(lineage.remaining(), POLICY.lineage_work_limit - 1);
        assert!(lookup("l-unknown").is_none());
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_and_legacy_calls_stay_blocking() {
        for input in [
            json!({"description": "d", "prompt": "p"}),
            json!({"description": "d", "prompt": "p", "background": false}),
            json!({"description": "d", "prompt": "p", "background": null, "task_id": "my-alias"}),
            json!({"description": "d", "prompt": "p", "__parent_ctx_tokens": 5}),
        ] {
            assert_eq!(TaskRequest::parse(&input), Ok(TaskRequest::Blocking));
        }
    }

    #[test]
    fn a_reserved_task_id_is_a_follow_up_whatever_else_the_call_says() {
        let id = ProtectedNamespace::fresh();
        for input in [
            json!({"task_id": id.handle().as_str(), "description": "d", "prompt": "p"}),
            json!({"task_id": id.alias(), "background": true, "tasks": 3}),
            json!({"task_id": id.spool_id().to_uppercase()}),
        ] {
            assert!(
                matches!(TaskRequest::parse(&input), Ok(TaskRequest::FollowUp(_))),
                "{input}"
            );
        }
    }

    #[test]
    fn background_shapes_are_frozen_in_declared_order() {
        let single = TaskRequest::parse(&json!({
            "description": "d", "prompt": "p", "background": true, "subagent_type": "x"
        }));
        let Ok(TaskRequest::Background(single)) = single else {
            panic!("single member");
        };
        assert_eq!(single.wake, WakeMode::Each);
        assert_eq!(single.members[0].subagent_type.as_deref(), Some("x"));

        let many = TaskRequest::parse(&json!({
            "background": true, "wake": "all",
            "tasks": [{"description": "a", "prompt": "1"}, {"description": "b", "prompt": "2"}]
        }));
        let Ok(TaskRequest::Background(many)) = many else {
            panic!("batch");
        };
        assert_eq!(many.wake, WakeMode::All);
        let order: Vec<_> = many
            .members
            .iter()
            .map(|m| m.description.as_str())
            .collect();
        assert_eq!(order, ["a", "b"]);
    }

    #[test]
    fn malformed_shapes_are_refused() {
        let member = json!({"description": "a", "prompt": "1"});
        for input in [
            json!({"background": "yes", "description": "d", "prompt": "p"}),
            json!({"background": true}),
            json!({"background": true, "tasks": []}),
            json!({"background": true, "tasks": "x"}),
            json!({"background": true, "tasks": [member], "prompt": "p"}),
            json!({"background": true, "tasks": [{"description": "a"}]}),
            json!({"background": true, "wake": "some", "description": "d", "prompt": "p"}),
            json!({"background": true, "task_id": "x", "description": "d", "prompt": "p"}),
            json!({"description": "d", "prompt": "p", "wake": "all"}),
            json!({"description": "d", "prompt": "p", "tasks": [member]}),
            json!({"description": "d", "prompt": "p", "background": false, "tasks": [member]}),
        ] {
            assert!(TaskRequest::parse(&input).is_err(), "{input}");
        }
    }
}

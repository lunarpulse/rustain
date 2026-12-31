use async_trait::async_trait;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::owned_tasks::{
    BackgroundBatch, CompletedTarget, EXPIRED_TEXT, ExecutionOutcome, FollowUpError, KEEP_MINUTES,
    MemberKey, MemberSlot, OwnedTabHost, OwnedTaskPolicy, OwnerTasks, RequestId, Target,
    TaskRequest, WakeMode, cancel_and_drain,
};
use crate::domain::models::owned_work::{LineageSet, OwnedRefusal, WorkPermit};
use crate::domain::models::{
    AgentId, AgentLaunchSpec, Capability, CapabilityError, CapabilityFlag, CapabilityId,
    CapabilityToken, ModelTier, NodeState, ProviderCapabilities, SubagentError, ToolResult,
    TraceContext, TransportKind, UnifiedDiff,
};
use crate::domain::ports::{
    AuthorityProvider, CapabilityProvider, LaunchContext, OwnedCall, OwnerKey, WorkOrigin,
    scope_launch,
};
use crate::domain::services::launch_spec_builder::LaunchSpecBuilder;
use crate::infrastructure::subagent::owned_funding::{OwnedFunding, OwnedLaunch};
use crate::infrastructure::subagent::park_slot::ParkSlot;
use crate::infrastructure::subagent::protected_ids::{ProtectedNamespace, names_a_path};

/// The one answer to every attempt to reach protected output without being its
/// owner: a foreign parent, a stale incarnation, a missing grant, a guessed or
/// expired id all read the same, so the answer reveals nothing about which id
/// exists.
const PROTECTED_DENIAL: &str = "That task output is not available to this caller.";

fn refused(content: impl Into<String>) -> ToolResult {
    ToolResult {
        tool_use_id: String::new(),
        content: content.into(),
        is_error: true,
        images: Vec::new(),
    }
}

fn launch_refused(reason: impl std::fmt::Display) -> ToolResult {
    refused(format!("Subagent launch refused: {reason}"))
}

type Authority = Arc<tokio::sync::RwLock<Option<(Arc<dyn AuthorityProvider>, CapabilityToken)>>>;

/// Validate `want` against the grant an owned call carries, scoped to the agent the grant
/// belongs to. Fails closed when no authority is bound.
async fn grant_valid(
    authority: &Authority,
    grant: &CapabilityToken,
    want: CapabilityFlag,
) -> Result<(), crate::domain::ports::AuthorityError> {
    let bound = authority.read().await.clone();
    match bound {
        Some((authority, _)) => authority.validate(grant, &want, &grant.scope).await,
        None => Err(crate::domain::ports::AuthorityError::Denied { flag: want }),
    }
}

/// Launch one child counted under the launching session, with `ctx` (when there is one)
/// available to the runner's entry.
async fn start_child(
    runner: &Arc<dyn crate::domain::ports::SubagentRunner>,
    spec: AgentLaunchSpec,
    cancel: CancellationToken,
    attempt: AgentId,
    conversation_id: &str,
    ctx: Option<LaunchContext>,
    room: Option<crate::infrastructure::runtime::room_dispatch::RoomScope>,
) -> Result<crate::domain::models::TaskHandle, SubagentError> {
    let launch = runner.launch(spec, cancel, None, attempt);
    // A task a turn spawns does not inherit the room's scope: the caller reads it before the
    // spawn and it is put back here, so the child is metered like the turn that started it.
    let launch = crate::infrastructure::runtime::room_dispatch::scoped(room, launch);
    let launch = async {
        match ctx {
            Some(ctx) => scope_launch(ctx, launch).await,
            None => launch.await,
        }
    };
    if conversation_id.is_empty() {
        launch.await
    } else {
        crate::domain::ports::LAUNCH_PARENT
            .scope(format!("session:{conversation_id}"), launch)
            .await
    }
}

/// Withdraws the mark of a successor on the way unless it was handed over.
struct PendingSuccessor {
    owned: Arc<OwnerTasks>,
    handle: Option<String>,
}

impl Drop for PendingSuccessor {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.owned.abort_follow_up(&handle);
        }
    }
}

/// A successor attempt of a finished child, ready to start.
struct SuccessorJob {
    owner: OwnerKey,
    spec: AgentLaunchSpec,
    funding: OwnedFunding,
    permit: WorkPermit,
    lineage: LineageSet,
    namespace: ProtectedNamespace,
    attempt: AgentId,
    park: Arc<ParkSlot>,
    note: LedgerNote,
    key: MemberKey,
    alias: String,
    previous: AgentId,
    cancel: CancellationToken,
    conversation_id: String,
    room: Option<crate::infrastructure::runtime::room_dispatch::RoomScope>,
}

/// Start a successor attempt under the child's own handle and account, link it to the
/// attempt before it, and take it into supervision before anything is acknowledged. Whatever
/// fails before that leaves the child as it was: it may be followed up again.
async fn start_successor(
    runner: Arc<dyn crate::domain::ports::SubagentRunner>,
    registry: Arc<crate::infrastructure::subagent::NodeTree>,
    owned: Arc<OwnerTasks>,
    job: SuccessorJob,
) -> Result<RequestId, FollowUpError> {
    let SuccessorJob {
        owner,
        spec,
        funding,
        permit,
        lineage,
        namespace,
        attempt,
        park,
        note,
        key,
        alias,
        previous,
        cancel,
        conversation_id,
        room,
    } = job;
    let handle_key = namespace.handle().as_str().to_owned();
    let undo = |owned: &OwnerTasks| {
        owned.abort_follow_up(&handle_key);
        owned.discard_batch(&key);
    };
    let ctx = LaunchContext::Counted {
        lineage,
        permit,
        attachment: Some(Box::new(
            OwnedLaunch::new(funding.clone(), namespace.clone()).parkable(Arc::clone(&park)),
        )),
    };
    let launched = start_child(
        &runner,
        spec,
        cancel,
        attempt,
        &conversation_id,
        Some(ctx),
        room,
    )
    .await;
    let task = match launched {
        Ok(task) => task,
        Err(_) => {
            undo(&owned);
            return Err(FollowUpError::Refused(OwnedRefusal::Host));
        }
    };
    if registry.status_rx(&task.agent_id).await.is_some()
        && registry
            .link_successor(&previous, &task.agent_id, alias)
            .await
            .is_err()
    {
        cancel_and_drain(task).await;
        undo(&owned);
        return Err(FollowUpError::Refused(OwnedRefusal::Host));
    }
    let adopted = owned.adopt_successor(&owner, &namespace, task, funding, note, key.clone(), park);
    if let Err(failure) = adopted {
        cancel_and_drain(failure.handle).await;
        owned.discard_batch(&key);
        return Err(FollowUpError::Refused(failure.refusal));
    }
    owned.seal_batch(&key).await;
    owned.request_id(&key).ok_or(FollowUpError::Uncertain)
}

/// One member of a background batch, ready to start.
struct LaunchItem {
    description: String,
    spec: AgentLaunchSpec,
    funding: OwnedFunding,
    slot: MemberSlot,
    permit: WorkPermit,
}

/// What a launch phase did.
struct LaunchReport {
    /// Handle and description of every child that started.
    started: Vec<(String, String)>,
    /// Why the batch stopped early, if it did.
    stopped: Option<String>,
    /// Members after the one that stopped it.
    unstarted: usize,
}

/// The launch phase of a background batch: everything after the whole batch was validated,
/// funded and registered. It owns what it needs, so it can run as a task of its own.
struct LaunchRun {
    runner: Arc<dyn crate::domain::ports::SubagentRunner>,
    owned: Arc<OwnerTasks>,
    authority: Authority,
    call: OwnedCall,
    cancel: CancellationToken,
    lineage: LineageSet,
    conversation_id: String,
    room: Option<crate::infrastructure::runtime::room_dispatch::RoomScope>,
    keys: Vec<MemberKey>,
    work: std::collections::VecDeque<LaunchItem>,
}

impl LaunchRun {
    async fn run(mut self) -> LaunchReport {
        let mut started = Vec::new();
        let mut stopped: Option<String> = None;
        let mut refused_here: Option<MemberKey> = None;
        while let Some(item) = self.work.pop_front() {
            let LaunchItem {
                description,
                spec,
                funding,
                slot,
                permit,
            } = item;
            let this = slot.member.clone();
            // Cancellation and the grant are rechecked for every slot.
            let recheck = if self.cancel.is_cancelled() || self.call.session_cancel.is_cancelled() {
                Some("cancelled before it started".to_owned())
            } else {
                grant_valid(&self.authority, &self.call.grant, CapabilityFlag::Spawn)
                    .await
                    .err()
                    .map(|err| format!("rejected by authority: {err}"))
            };
            if let Some(reason) = recheck {
                permit.refund_pre_effect();
                self.owned.release_slots([&slot]);
                stopped = Some(reason);
                refused_here = this;
                break;
            }
            let ctx = LaunchContext::Counted {
                lineage: self.lineage.clone(),
                permit,
                attachment: Some(Box::new(
                    OwnedLaunch::new(funding.clone(), slot.namespace.clone())
                        .parkable(Arc::clone(&slot.park)),
                )),
            };
            let launched = start_child(
                &self.runner,
                spec,
                self.call.session_cancel.child_token(),
                slot.attempt.clone(),
                &self.conversation_id,
                Some(ctx),
                self.room.clone(),
            )
            .await;
            let handle = match launched {
                Ok(handle) => handle,
                Err(error) => {
                    self.owned.release_slots([&slot]);
                    stopped = Some(map_subagent_error(error).content);
                    refused_here = this;
                    break;
                }
            };
            match self.owned.adopt(slot, handle, funding) {
                Ok(id) => started.push((id.as_str().to_owned(), description)),
                Err(failure) => {
                    cancel_and_drain(failure.handle).await;
                    stopped = Some(failure.refusal.to_string());
                    refused_here = this;
                    break;
                }
            }
        }
        // A definite refusal before a member's effect gives its unit back. Every member that
        // did not start is told to the owner as a host fact in its declared slot.
        let unstarted = self.work.len();
        let mut unlaunched: Vec<MemberKey> = refused_here.into_iter().collect();
        for item in self.work.drain(..) {
            item.permit.refund_pre_effect();
            self.owned.release_slots([&item.slot]);
            unlaunched.extend(item.slot.member);
        }
        let why = stopped.as_deref().unwrap_or("it was not started");
        for key in unlaunched {
            self.owned
                .finish_member(&key, ExecutionOutcome::Refused(why.to_owned()))
                .await;
        }
        if let Some(first) = self.keys.first() {
            self.owned.seal_batch(first).await;
        }
        LaunchReport {
            started,
            stopped,
            unstarted,
        }
    }
}

#[cfg(feature = "session-visit")]
use crate::domain::models::worker_report::{VisitAttemptLink, frame_visit};
#[cfg(feature = "session-visit")]
use crate::infrastructure::subagent::session_history::SessionHistory;

/// What determines where a provider entry sends a request and with which
/// credential. Edits to anything else (discovery TTL, model filter, window
/// hints) never change the destination, so they must not refuse a child.
fn destination_key(entry: &crate::domain::models::ProviderConfig) -> serde_json::Value {
    serde_json::json!({
        "provider_id": entry.provider_id,
        "model_id": entry.model_id,
        "api_key_env": entry.api_key_env,
        "auth_header": entry.auth_header,
        "enabled": entry.enabled,
        "kind": entry.kind,
        "base_url": entry.base_url,
    })
}

/// The destination key of every configured provider entry, by id.
fn destination_table(
    providers: &std::collections::BTreeMap<String, crate::domain::models::ProviderConfig>,
) -> serde_json::Value {
    serde_json::Value::Object(
        providers
            .iter()
            .map(|(id, entry)| (id.clone(), destination_key(entry)))
            .collect(),
    )
}

/// Where child launches read the trusted failover policy and the daily-cap flag.
/// A spend limit being configured means child attempts cannot be settled against
/// it before the next admission, so a routed child never gets alternatives.
enum FailoverSource {
    Fixed {
        config: crate::domain::models::FailoverConfig,
        spend_capped: bool,
    },
    Live {
        config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>,
        /// The provider-entry table the router was built from (startup).
        built: Option<serde_json::Value>,
    },
}

impl FailoverSource {
    /// Runs `f` on the snapshot current at this call. Synchronous, so the
    /// snapshot guard is never held across an `.await`.
    fn read<R>(&self, f: impl FnOnce(&crate::domain::models::FailoverConfig, bool) -> R) -> R {
        match self {
            Self::Fixed {
                config,
                spend_capped,
            } => f(config, *spend_capped),
            Self::Live { config, .. } => {
                let current = config.load();
                f(&current.failover, current.budget.daily_limit_usd.is_some())
            }
        }
    }

    /// The operator's current default model, when a live configuration exists.
    fn default_model(&self) -> Option<String> {
        match self {
            Self::Fixed { .. } => None,
            Self::Live { config, .. } => {
                let model = config.load().model.clone();
                (!model.is_empty()).then_some(model)
            }
        }
    }

    /// Whether every provider entry `targets` names is, now, exactly the entry
    /// the router dispatches from. A fixed source has no reload to diverge from.
    fn entries_match_dispatch(&self, targets: &[crate::domain::models::ModelTarget]) -> bool {
        match self {
            Self::Fixed { .. } => true,
            Self::Live { config, built } => {
                let Some(built) = built.as_ref().and_then(serde_json::Value::as_object) else {
                    return false;
                };
                let current = config.load();
                targets.iter().all(|target| {
                    match (
                        built.get(&target.provider),
                        current.provider.get(&target.provider),
                    ) {
                        (Some(built), Some(now)) => &destination_key(now) == built,
                        // Not a configured entry on either side (a built-in).
                        (None, None) => true,
                        _ => false,
                    }
                })
            }
        }
    }
}

pub struct SubagentProvider {
    runner: Arc<dyn crate::domain::ports::SubagentRunner>,
    registry: Arc<crate::infrastructure::subagent::NodeTree>,
    agent_registry: Arc<tokio::sync::RwLock<crate::adapters::agent_registry::AgentRegistry>>,
    model_router: Arc<dyn crate::domain::ports::ProviderInfoPort>,
    spool: Arc<crate::infrastructure::subagent::SubagentSpool>,
    /// Story 10.7 — track running tasks by user-provided task_id for resume semantics.
    running_tasks: Arc<tokio::sync::RwLock<std::collections::HashMap<String, RunningTask>>>,
    /// Stable alias → latest terminal generation and its durable spool.
    completed_tasks: Arc<tokio::sync::RwLock<std::collections::HashMap<String, CompletedTask>>>,
    /// Story 10.7 — optional usage ledger for per-call TokenUsage recording (AC-10-7-12).
    ledger: Arc<tokio::sync::RwLock<Option<Arc<dyn crate::domain::ports::UsageLedgerPort>>>>,
    authority: Arc<tokio::sync::RwLock<Option<(Arc<dyn AuthorityProvider>, CapabilityToken)>>>,
    /// Story 23.6: operator-owned role map, routes and the spend-cap flag.
    failover: FailoverSource,
    /// Story 23.7: set when isolated children are Git worktrees. This path has
    /// no durable review artifact for an isolated change, so such a launch is
    /// refused before it starts.
    isolated_direct_refused: bool,
    /// Story 23.7 (AC5/AC6): a per-child allowance is configured, so EVERY
    /// child is pinned to its serving route (even without a failover table) and
    /// its operations are reserved, settled and written to the usage ledger.
    child_accounting: bool,
    /// Story 27.2: the supervisor of owned background children. Absent unless the
    /// composition passes an explicit policy; no composition does in slice 1.
    owned: Option<Arc<OwnerTasks>>,
    /// Story 26.11: the host's decision on every launch. Present only in a host whose turns
    /// are not all an operator's (the daemon). Such a provider also offers only the plain
    /// foreground `task`: a description and a prompt.
    launch_gate: Option<Arc<dyn crate::domain::ports::LaunchGate>>,
    /// Story 26.11 (replay confinement): the only tools a gated host's worker holds, when the
    /// host narrows them. Advertised and executed as the worker definition's allowlist, so a
    /// call outside it is refused at dispatch whatever the model asks for.
    leaf_tools: Option<Vec<String>>,
    /// A gated host whose sandbox does not confine command children offers its worker no
    /// command tool (Story 26.11).
    commands_withheld: bool,
    #[cfg(feature = "session-visit")]
    session_history: Option<Arc<SessionHistory>>,
}

struct RunningTask {
    agent_id: crate::domain::models::AgentId,
    generated_task_id: String,
}

#[derive(Clone)]
struct CompletedTask {
    agent_id: crate::domain::models::AgentId,
    generated_task_id: String,
}

/// What a task's terminal handling needs, shared by the blocking wait and the
/// owned supervisor so both settle a child the same way.
#[derive(Clone)]
pub(super) struct Settlement {
    runner: Arc<dyn crate::domain::ports::SubagentRunner>,
    spool: Arc<crate::infrastructure::subagent::SubagentSpool>,
    registry: Arc<crate::infrastructure::subagent::NodeTree>,
    running_tasks: Arc<tokio::sync::RwLock<std::collections::HashMap<String, RunningTask>>>,
    completed_tasks: Arc<tokio::sync::RwLock<std::collections::HashMap<String, CompletedTask>>>,
    ledger: Arc<tokio::sync::RwLock<Option<Arc<dyn crate::domain::ports::UsageLedgerPort>>>>,
}

/// What the per-call ledger row of a task records.
pub(super) struct LedgerNote {
    pub(super) conversation_id: String,
    pub(super) routed: bool,
    pub(super) prompt_len: usize,
    pub(super) model: String,
    pub(super) tier: ModelTier,
    pub(super) parent_ctx_tokens: u32,
}

/// The node label of a worker a gated host launched: how a restart recognises its own.
use crate::infrastructure::subagent::node_recovery::DAEMON_WORKER_LABEL;

/// The worker a gated host launches: the default worker without the tools that persist or
/// steer anything outside the workspace and the writer's cards (shared memory, plans, skill
/// activation, questions to a terminal that is not there). Advertised and executed under the
/// same exclusion, like any agent definition's.
fn daemon_worker_def(without_commands: bool) -> crate::domain::models::agent::AgentDef {
    let mut def = crate::domain::models::agent::AgentDef::default_worker();
    let commands: &[&str] = if without_commands {
        &["Bash", "bash"]
    } else {
        &[]
    };
    def.exclude_tools = Some(
        commands
            .iter()
            .copied()
            .chain([
                "remember",
                "remember_fact",
                "propose_plan",
                "exit_plan_mode",
                "activate_skill",
                "AskUserQuestion",
                "propose_team_message",
            ])
            .map(str::to_owned)
            .collect(),
    );
    def
}

/// A child's terminal output: its outcome flag and the text a caller reports.
pub(super) struct Terminal {
    pub(super) is_error: bool,
    pub(super) content: String,
    pub(super) output_unreadable: bool,
}

impl Settlement {
    pub(super) fn spool(&self) -> Arc<crate::infrastructure::subagent::SubagentSpool> {
        Arc::clone(&self.spool)
    }

    /// Consume an isolated child's change (story 23.7, AC3) and read its output.
    /// The direct path has no review-artifact store, so an isolated change is
    /// never reported as a plain success: an empty change is an explicit discard;
    /// a worktree patch or a failed capture is surfaced, and the unconfirmed
    /// checkout is retained.
    pub(super) async fn collect(
        &self,
        agent_id: &AgentId,
        task_id: &str,
        isolation_diff_rx: Option<tokio::sync::oneshot::Receiver<UnifiedDiff>>,
        last_status: Option<NodeState>,
    ) -> Terminal {
        let mut capture_problem: Option<&'static str> = None;
        if let Some(diff_rx) = isolation_diff_rx {
            match tokio::time::timeout(std::time::Duration::from_secs(30), diff_rx).await {
                Ok(Ok(diff)) if diff.is_empty() => {
                    self.runner.release_capture(agent_id).await;
                }
                Ok(Ok(diff)) => {
                    if diff.backend == crate::domain::models::ProvisioningTier::GitWorktree {
                        capture_problem = Some(
                            "its isolated changes were not stored for review; the checkout is retained for recovery",
                        );
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    capture_problem = Some("its isolated changes could not be captured");
                }
            }
        }
        let is_error = capture_problem.is_some()
            || matches!(
                last_status,
                Some(NodeState::Failed) | Some(NodeState::Cancelled)
            );
        let mut output_unreadable = false;
        let mut content = match self.spool.read_tail(task_id, 8192).await {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => {
                if is_error {
                    format!(
                        "Subagent terminated with status: {:?}",
                        last_status.unwrap_or(NodeState::Failed)
                    )
                } else {
                    "(subagent completed with no output)".into()
                }
            }
            Err(e) => {
                tracing::warn!(task_id = %task_id, error = %e, "Failed to read spool tail");
                output_unreadable = true;
                if is_error {
                    format!("Subagent failed and spool tail unreadable: {}", e)
                } else {
                    format!("Subagent completed but spool tail unreadable: {}", e)
                }
            }
        };
        if let Some(problem) = capture_problem {
            content = format!("Subagent finished, but {problem}.\n{content}");
        }
        Terminal {
            is_error,
            content,
            output_unreadable,
        }
    }

    /// Bind the stable alias, remember the generation as completed and drop the
    /// running entry. `bind` is false for a successor, whose alias is already bound.
    pub(super) async fn bind_completed(
        &self,
        agent_id: &AgentId,
        task_id: &str,
        alias: &str,
        bind: bool,
    ) -> Result<(), SubagentError> {
        if bind && self.registry.status_rx(agent_id).await.is_some() {
            self.registry.bind_alias(agent_id, alias.to_owned()).await?;
        }
        self.completed_tasks.write().await.insert(
            alias.to_owned(),
            CompletedTask {
                agent_id: agent_id.clone(),
                generated_task_id: task_id.to_owned(),
            },
        );
        self.running_tasks
            .write()
            .await
            .retain(|_, running| running.generated_task_id != task_id);
        Ok(())
    }

    /// Record the per-call TokenUsage row (P3 fix: keyed by the call's conversation).
    /// A routed child writes one real receipt per admitted attempt itself.
    pub(super) async fn record_usage(&self, note: &LedgerNote, content: &str) {
        let ledger_guard = self.ledger.read().await;
        if let Some(ledger) = &*ledger_guard {
            if !note.conversation_id.is_empty() && !note.routed {
                let tokens_in = note.prompt_len as u32 / 4;
                let tokens_out = content.len() as u32 / 4;
                let entry = crate::domain::models::usage::UsageLedgerEntry {
                    child: None,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    session_id: note.conversation_id.clone(),
                    conversation_id: note.conversation_id.clone(),
                    provider_id: "subagent".into(),
                    model: note.model.clone(),
                    tier: note.tier,
                    step_kind: Some(crate::domain::models::StepKind::Plan),
                    escalation_reason: crate::domain::models::router::EscalationReason::None,
                    usage: crate::domain::models::usage::TokenUsage {
                        tokens_in,
                        tokens_out,
                        parent_ctx: note.parent_ctx_tokens,
                        cache_creation_tokens: None,
                        cache_read_tokens: None,
                        reasoning_tokens: None,
                    },
                    provenance: None,
                };
                let _ = ledger.append(entry).await;
            }
        }
    }
}

/// The trusted and parsed per-call context of a `task` call.
struct CallInputs {
    parent_ctx_tokens: u32,
    parent_trace: Option<TraceContext>,
    parent_effort: crate::domain::models::reasoning::Reasoning,
    parent: crate::domain::models::DelegationRestrictions,
    conversation_id: String,
}

/// The agent definition, model and route a launch resolved to.
struct ResolvedLaunch {
    agent_def: crate::domain::models::agent::AgentDef,
    effective_model: String,
    tier: ModelTier,
    model_route: Option<crate::domain::models::failover::ChildRoute>,
}

/// A launch spec ready for the runner.
struct BuiltLaunch {
    spec: AgentLaunchSpec,
    routed: bool,
    effective_model: String,
    tier: ModelTier,
}

#[cfg(feature = "session-visit")]
#[derive(Default)]
struct TaskCapture {
    link: Option<VisitAttemptLink>,
}

/// Dropping an invocation before it produces a result revokes the live grant.
/// An offer, if one was made on completion, is separately owned by the custodian.
#[cfg(feature = "session-visit")]
struct LiveVisit<'a> {
    history: &'a SessionHistory,
    root: &'a str,
    attempt: AgentId,
}

#[cfg(feature = "session-visit")]
impl Drop for LiveVisit<'_> {
    fn drop(&mut self) {
        self.history.forget(&self.attempt);
    }
}

impl SubagentProvider {
    pub fn registry(&self) -> &Arc<crate::infrastructure::subagent::NodeTree> {
        &self.registry
    }

    pub fn spool(&self) -> &Arc<crate::infrastructure::subagent::SubagentSpool> {
        &self.spool
    }

    pub fn runner(&self) -> &Arc<dyn crate::domain::ports::SubagentRunner> {
        &self.runner
    }

    pub fn agent_registry(
        &self,
    ) -> &Arc<tokio::sync::RwLock<crate::adapters::agent_registry::AgentRegistry>> {
        &self.agent_registry
    }

    pub fn new(
        runner: Arc<dyn crate::domain::ports::SubagentRunner>,
        registry: Arc<crate::infrastructure::subagent::NodeTree>,
        agent_registry: Arc<tokio::sync::RwLock<crate::adapters::agent_registry::AgentRegistry>>,
        model_router: Arc<dyn crate::domain::ports::ProviderInfoPort>,
        spool: Arc<crate::infrastructure::subagent::SubagentSpool>,
    ) -> Self {
        Self {
            runner,
            registry,
            agent_registry,
            model_router,
            spool,
            running_tasks: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            completed_tasks: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            ledger: Arc::new(tokio::sync::RwLock::new(None)),
            authority: Arc::new(tokio::sync::RwLock::new(None)),
            failover: FailoverSource::Fixed {
                config: crate::domain::models::FailoverConfig::default(),
                spend_capped: false,
            },
            isolated_direct_refused: false,
            child_accounting: false,
            owned: None,
            launch_gate: None,
            leaf_tools: None,
            commands_withheld: false,
            #[cfg(feature = "session-visit")]
            session_history: None,
        }
    }

    /// Story 26.11: narrow a gated host's worker to exactly `tools`. Only narrows: the worker
    /// still holds nothing the gated worker definition excludes.
    #[must_use]
    pub fn with_leaf_tools(mut self, tools: Vec<String>) -> Self {
        self.leaf_tools = Some(tools);
        self
    }

    /// Story 26.11: bind the host's launch gate. A gated provider offers only the plain
    /// foreground `task` and asks the gate before it starts any child.
    #[must_use]
    pub fn with_launch_gate(mut self, gate: Arc<dyn crate::domain::ports::LaunchGate>) -> Self {
        self.launch_gate = Some(gate);
        self
    }

    /// The worker of a gated host is offered no command tool.
    pub fn without_commands(mut self) -> Self {
        self.commands_withheld = true;
        self
    }

    /// The gate this provider asks, when the host bound one.
    pub fn launch_gate(&self) -> Option<&Arc<dyn crate::domain::ports::LaunchGate>> {
        self.launch_gate.as_ref()
    }

    /// Story 26.11: wait until every child this provider's runner started has released its
    /// slot. Called after the cancellation of a turn or of the daemon.
    pub async fn drain(&self) {
        self.runner.drain().await;
    }

    /// Story 23.6: the operator-owned role map and routes, fixed for the
    /// provider's life (embedders and tests without a reloadable config).
    pub fn with_failover(
        mut self,
        failover: crate::domain::models::FailoverConfig,
        spend_capped: bool,
    ) -> Self {
        self.failover = FailoverSource::Fixed {
            config: failover,
            spend_capped,
        };
        self
    }

    /// Story 23.6: follow the live trusted configuration. The role map, routes
    /// and the daily-cap flag are read from the current snapshot at every new
    /// launch, so a reload applies to children launched afterwards only.
    pub fn with_live_failover(
        mut self,
        config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>,
    ) -> Self {
        let built = Some(destination_table(&config.load().provider));
        self.failover = FailoverSource::Live { config, built };
        self
    }

    /// Apply the same explicit-model > role > default selection to a spec built
    /// elsewhere (plan task delegation). The definition's own model is explicit.
    pub fn route_spec(
        &self,
        agent_def: &crate::domain::models::agent::AgentDef,
        spec: &mut AgentLaunchSpec,
        session_id: &str,
    ) -> Result<(), String> {
        if let Some(route) = self.child_route(agent_def, &spec.effective_model, session_id)? {
            spec.effective_model.clone_from(&route.targets[0].model);
            spec.model_route = Some(route);
        }
        Ok(())
    }

    /// Story 23.6 AC4: the targets a child's requests are pinned to. An explicit
    /// model on the resolved definition wins, then the role mapping for the
    /// resolved definition's own name, then the tier/default model; a route keyed
    /// by the selected pair adds its alternatives, and a pair without one stays
    /// pinned. `None` keeps the legacy dispatch.
    fn child_route(
        &self,
        agent_def: &crate::domain::models::agent::AgentDef,
        resolved_model: &str,
        session_id: &str,
    ) -> Result<Option<crate::domain::models::failover::ChildRoute>, String> {
        self.route_for(
            &agent_def.name,
            agent_def.model.as_deref(),
            resolved_model,
            session_id,
        )
    }

    /// The routing rule shared by `task`, plan delegation and fork/join spokes,
    /// read against the CURRENT trusted failover snapshot at every call: a launch
    /// started after a config reload follows the reloaded policy, while children
    /// already running keep the route they were given at their own launch.
    fn route_for(
        &self,
        role_name: &str,
        explicit_model: Option<&str>,
        resolved_model: &str,
        session_id: &str,
    ) -> Result<Option<crate::domain::models::failover::ChildRoute>, String> {
        let route = self.failover.read(|failover, spend_capped| {
            if failover.is_empty() && !self.child_accounting {
                return None;
            }
            let (selected, mapped) = failover.select_target(
                role_name,
                explicit_model,
                &self.model_router.active_delegate_id(),
                resolved_model,
            );
            let mut targets = failover.chain_for(&selected);
            let authorized = targets.len();
            if spend_capped {
                // Fail closed: no enforceable settlement for a capped operation.
                targets.truncate(1);
            }
            if authorized < 2 && !mapped && !self.child_accounting {
                return None;
            }
            Some(crate::domain::models::failover::ChildRoute {
                role: role_name.to_owned(),
                session_id: session_id.to_owned(),
                targets,
            })
        });
        // A reload publishes a new config but never rebuilds the router: a route
        // is honoured only against the provider entries that dispatch it.
        match route {
            Some(route) if !self.failover.entries_match_dispatch(&route.targets) => Err(format!(
                "{}: the provider entries of this route changed after startup (config reload); restart to apply them.",
                crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
            )),
            other => Ok(other),
        }
    }

    /// Story 23.7: route every child so its provider operations are accounted
    /// against the configured per-child allowance.
    pub fn with_child_accounting(mut self) -> Self {
        self.child_accounting = true;
        self
    }

    /// Refuse isolated direct tasks (worktree backend: no durable review here).
    pub fn refusing_isolated_direct_tasks(mut self) -> Self {
        self.isolated_direct_refused = true;
        self
    }

    #[cfg(feature = "session-visit")]
    pub(crate) fn with_session_history(mut self, history: Arc<SessionHistory>) -> Self {
        self.session_history = Some(history);
        self
    }

    #[cfg(feature = "session-visit")]
    pub(crate) fn session_history(&self) -> Option<&Arc<SessionHistory>> {
        self.session_history.as_ref()
    }

    /// Story 27.2: allow owned background tasks under an explicit policy.
    pub(crate) fn with_owned_policy(self, policy: OwnedTaskPolicy) -> Self {
        self.with_owned_policy_on(
            policy,
            Arc::new(crate::domain::clock::SystemClock::default()),
        )
    }

    /// [`Self::with_owned_policy`] with the clock that times how long a settled child is kept.
    pub(crate) fn with_owned_policy_on(
        mut self,
        policy: OwnedTaskPolicy,
        clock: Arc<dyn crate::domain::clock::Clock>,
    ) -> Self {
        self.owned = Some(Arc::new(OwnerTasks::new(policy, self.settlement(), clock)));
        self
    }

    pub(crate) fn owned_tasks(&self) -> Option<&Arc<OwnerTasks>> {
        self.owned.as_ref()
    }

    /// The host's door to each tab's delivery path, set once by the interactive event
    /// loop. Without a policy there is nothing to deliver and the call changes nothing.
    pub fn set_tab_host(&self, host: Arc<dyn OwnedTabHost>) {
        if let Some(owned) = &self.owned {
            owned.set_tab_host(host);
        }
    }

    /// Fence `owner`, cancel every owned child it holds and wait for each to
    /// settle. Idempotent; a no-op when it owns none.
    pub async fn shutdown(&self, owner: &OwnerKey) {
        if let Some(owned) = &self.owned {
            owned.shutdown_owner(owner).await;
        }
    }

    fn settlement(&self) -> Settlement {
        Settlement {
            runner: Arc::clone(&self.runner),
            spool: Arc::clone(&self.spool),
            registry: Arc::clone(&self.registry),
            running_tasks: Arc::clone(&self.running_tasks),
            completed_tasks: Arc::clone(&self.completed_tasks),
            ledger: Arc::clone(&self.ledger),
        }
    }

    async fn predecessor_for_alias(&self, alias: &str) -> Option<CompletedTask> {
        if let Some(task) = self.completed_tasks.read().await.get(alias).cloned() {
            return Some(task);
        }
        let agent_id = self.registry.resolve_alias(alias).await?;
        let generated_task_id = match self.spool.task_id_for_agent(&agent_id).await {
            Ok(Some(task_id)) => task_id,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%alias, %error, "Failed to resolve recovered successor spool");
                return None;
            }
        };
        Some(CompletedTask {
            agent_id,
            generated_task_id,
        })
    }

    /// Story 10.7 — wire the usage ledger for per-call TokenUsage recording (AC-10-7-12).
    pub async fn set_ledger(&self, ledger: Arc<dyn crate::domain::ports::UsageLedgerPort>) {
        *self.ledger.write().await = Some(ledger);
    }

    pub async fn set_authority(
        &self,
        authority: Arc<dyn AuthorityProvider>,
        root_authority: CapabilityToken,
    ) {
        *self.authority.write().await = Some((authority, root_authority));
    }
}

#[async_trait]
impl CapabilityProvider for SubagentProvider {
    fn protocol(&self) -> &str {
        "subagent"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_streaming: false,
            supports_list_changed: true,
            supports_native_retrieval: None,
            max_tool_count: Some(10),
            transport_kind: TransportKind::InProcess,
        }
    }

    async fn discover(&self) -> Result<Vec<Capability>, CapabilityError> {
        // Story 10.7 — advertise the generic `task` tool + `read_task_output` escape hatch.
        let mut caps = vec![
            Capability {
                trust: crate::domain::models::TrustTier::Verified,
                id: CapabilityId {
                    protocol: "subagent".into(),
                    server: String::new(),
                    tool: "task".into(),
                },
                name: "task".into(),
                // Only a session whose operator opted in to background tasks is told of them.
                description: if self.owned.is_some() {
                    super::owned_profile::task_description()
                } else if self.launch_gate.is_some() {
                    "Run one foreground worker on a self-contained job and return its final result text (bounded 8 KB tail). The operator approves each launch.".into()
                } else {
                    "Dispatch an isolated subagent task and return the final result text (bounded 8 KB tail).".into()
                },
                input_schema: if self.owned.is_some() {
                    super::owned_profile::task_schema()
                } else if self.launch_gate.is_some() {
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "description": { "type": "string", "description": "Short description of the task" },
                            "prompt": { "type": "string", "description": "Full prompt to send to the worker" }
                        },
                        "required": ["description", "prompt"],
                        "additionalProperties": false
                    })
                } else {
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "description": { "type": "string", "description": "Short description of the task" },
                            "prompt": { "type": "string", "description": "Full prompt to send to the subagent" },
                            "subagent_type": { "type": "string", "description": "Agent definition name (from .claude/agents/); omit for default worker" },
                            "task_id": { "type": "string", "description": "Optional session id for resuming a prior task" },
                            "tier_hint": { "type": "string", "description": "Optional model tier hint (e.g. 'cheap', 'flagship')" }
                        },
                        "required": ["description", "prompt"]
                    })
                },
                parallel_safe: true,
            },
            Capability {
                trust: crate::domain::models::TrustTier::Verified,
                id: CapabilityId {
                    protocol: "subagent".into(),
                    server: String::new(),
                    tool: "read_task_output".into(),
                },
                name: "read_task_output".into(),
                description: "Read a byte range from a task's spool file. Use when the 8 KB tail was truncated.".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "Task id returned by the task tool" },
                        "range": { "type": "string", "description": "Byte range in the form 'start-end' or 'start-' (optional, defaults to full file)" }
                    },
                    "required": ["task_id"]
                }),
                parallel_safe: true,
            },
        ];

        // A gated host offers the launch alone: reading another task's spool output is not part
        // of it (Story 26.11).
        if self.launch_gate.is_some() {
            caps.retain(|cap| cap.name != "read_task_output");
        }

        // Also advertise discovered custom agents from AgentRegistry.
        let guard = self.agent_registry.read().await;
        let agents = guard.agents();
        for agent in agents.iter().cloned() {
            caps.push(Capability {
                trust: crate::domain::models::TrustTier::Verified,
                id: CapabilityId {
                    protocol: "subagent".into(),
                    server: String::new(),
                    tool: agent.name.clone(),
                },
                name: agent.name,
                description: agent.description,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string" }
                    },
                    "required": ["prompt"]
                }),
                parallel_safe: false,
            });
        }

        Ok(caps)
    }

    async fn invoke(
        &self,
        id: &CapabilityId,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, CapabilityError> {
        self.invoke_scoped(id, input, cancel, None, None).await
    }
}

impl SubagentProvider {
    /// The one entry of both tools (`task`, `read_task_output`) and of the
    /// discovered per-agent capabilities. `call` is the trusted description of an
    /// owned, background-capable call; `None` is every other caller. A task id in
    /// the protected namespace is classified before anything is joined, looked
    /// up, stat'ed, read or launched. `visit_root` is the trusted conversation of
    /// an interactive Session Visit capture, whose result framing happens here,
    /// inside the checked dispatch.
    pub(crate) async fn invoke_scoped(
        &self,
        id: &CapabilityId,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
        visit_root: Option<&str>,
    ) -> Result<ToolResult, CapabilityError> {
        match id.tool.as_str() {
            "task" => self.dispatch_task(input, cancel, call, visit_root).await,
            "read_task_output" => self.invoke_read_task_output(input, cancel, call).await,
            // Legacy per-agent capabilities (discovered agents)
            _ => self.invoke_legacy_agent(id, input, cancel, call).await,
        }
    }

    async fn dispatch_task(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
        visit_root: Option<&str>,
    ) -> Result<ToolResult, CapabilityError> {
        let request = TaskRequest::parse(&input)
            .map_err(|reason| CapabilityError::InvocationFailed("subagent".into(), reason))?;
        match request {
            TaskRequest::Blocking => self.run_blocking(input, cancel, call, visit_root).await,
            TaskRequest::Background(batch) => {
                self.invoke_background(batch, input, cancel, call).await
            }
            TaskRequest::FollowUp { handle, prompt } => Ok(self
                .invoke_follow_up(&handle, prompt, input, cancel, call)
                .await),
        }
    }

    #[cfg(feature = "session-visit")]
    async fn run_blocking(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
        visit_root: Option<&str>,
    ) -> Result<ToolResult, CapabilityError> {
        let mut capture = TaskCapture::default();
        let mut result = self
            .invoke_task(input, cancel, call, visit_root, &mut capture)
            .await?;
        result.content = match capture.link {
            Some(link) => frame_visit(&result.content, link),
            None => result.content,
        };
        Ok(result)
    }

    #[cfg(not(feature = "session-visit"))]
    async fn run_blocking(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
        _visit_root: Option<&str>,
    ) -> Result<ToolResult, CapabilityError> {
        self.invoke_task(input, cancel, call).await
    }

    /// The delegation lineage a call spends from: the operator turn's own (seeded by its first
    /// counted launch) or the one a result-driven turn carries; with none, nothing starts.
    fn call_lineage(owned: &OwnerTasks, call: &OwnedCall) -> Result<LineageSet, ToolResult> {
        match &call.origin {
            WorkOrigin::Operator(cell) => Ok(cell
                .get_or_init(|| LineageSet::seed(owned.policy().lineage_work_limit))
                .clone()),
            WorkOrigin::Result(Some(lineage)) => Ok(lineage.clone()),
            WorkOrigin::Result(None) => Err(launch_refused(OwnedRefusal::Lineage)),
        }
    }

    /// `task(task_id: <handle>, prompt)`: give an owned child a new request. A reserved task id
    /// names an owned child; everything a stranger could learn from is behind the owner check,
    /// which answers with the one uniform denial.
    async fn invoke_follow_up(
        &self,
        handle: &str,
        prompt: Option<String>,
        mut input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
    ) -> ToolResult {
        let (Some(owned), Some(call)) = (self.owned.as_ref(), call) else {
            return refused(PROTECTED_DENIAL);
        };
        if owned
            .authorize(&call.owner, &call.grant.id, handle)
            .is_none()
        {
            if owned.was_expired(&call.owner, &call.grant.id, handle) {
                return refused(EXPIRED_TEXT);
            }
            return refused(PROTECTED_DENIAL);
        }
        let Some(prompt) = prompt else {
            return refused("Missing 'prompt'");
        };
        if cancel.is_cancelled() || call.session_cancel.is_cancelled() {
            return refused("Follow-up cancelled.");
        }
        if let Err(err) = self
            .validate_grant(&call.grant, CapabilityFlag::Spawn)
            .await
        {
            return refused(format!("Subagent launch rejected by authority: {err}"));
        }
        let mut inputs = match Self::take_call_inputs(&mut input, None) {
            Ok(inputs) => inputs,
            Err(refusal) => return refusal,
        };
        // A follow-up runs under the restrictions of the call that makes it.
        inputs.parent = call.restrictions.clone();
        let lineage = match Self::call_lineage(owned, call) {
            Ok(lineage) => lineage,
            Err(refusal) => return refusal,
        };
        if let Err(refusal) = owned.ensure_delivery(&call.owner).await {
            return launch_refused(refusal);
        }
        let target = match owned.begin_follow_up(call, handle) {
            Ok(target) => target,
            Err(error) => return refused(Self::follow_up_refusal(handle, error)),
        };
        let result = match target {
            Target::Parked(parked) => {
                let Some(permit) = lineage.reserve(1).ok().and_then(|mut p| p.pop()) else {
                    return launch_refused(OwnedRefusal::Lineage);
                };
                // The claim runs as a task of its own: a turn cancelled while it is awaited
                // cannot leave the handoff half done.
                let (owned, owner) = (Arc::clone(owned), call.owner.clone());
                tokio::spawn(async move {
                    owned
                        .claim_parked(&owner, parked, prompt, permit, lineage)
                        .await
                })
                .await
                .unwrap_or(Err(FollowUpError::Uncertain))
            }
            Target::Completed(done) => {
                // A call dropped while the successor is prepared must not leave the child
                // marked as having one on the way.
                let mut pending = PendingSuccessor {
                    owned: Arc::clone(owned),
                    handle: Some(handle.to_owned()),
                };
                let job = self
                    .prepare_successor(call, owned, &done, &prompt, &inputs, lineage)
                    .await;
                pending.handle = None;
                match job {
                    Ok(job) => {
                        let runner = Arc::clone(&self.runner);
                        let registry = Arc::clone(&self.registry);
                        let owned = Arc::clone(owned);
                        tokio::spawn(start_successor(runner, registry, owned, job))
                            .await
                            .unwrap_or(Err(FollowUpError::Uncertain))
                    }
                    Err(refusal) => {
                        owned.abort_follow_up(handle);
                        return refusal;
                    }
                }
            }
        };
        match result {
            Ok(request) => ToolResult {
                tool_use_id: String::new(),
                content: format!(
                    "Follow-up accepted for {handle}; request {}. Its answer arrives as a new \
                     result for this task.",
                    request.as_str()
                ),
                is_error: false,
                images: Vec::new(),
            },
            Err(error) => refused(Self::follow_up_refusal(handle, error)),
        }
    }

    /// What the owner is told when a follow-up of `handle` was refused. A task that did not
    /// complete is named by its read, which stays open until it expires.
    fn follow_up_refusal(handle: &str, error: FollowUpError) -> String {
        match error {
            FollowUpError::Ended(_) => format!(
                "Follow-up of {handle} refused: {error}. Read it with read_task_output task_id \
                 \"{handle}\"."
            ),
            _ => format!("Follow-up refused: {error}"),
        }
    }

    /// Everything a successor attempt needs before anything starts: its spec (the earlier
    /// output as marked context), its funding from the same account, one unit of work and its
    /// declared member. Nothing here has an effect that is not undone on a refusal.
    async fn prepare_successor(
        &self,
        call: &OwnedCall,
        owned: &Arc<OwnerTasks>,
        done: &CompletedTarget,
        prompt: &str,
        inputs: &CallInputs,
        lineage: LineageSet,
    ) -> Result<SuccessorJob, ToolResult> {
        let (subagent_type, tier_hint, description) = match &done.input {
            Some(input) => (
                input.subagent_type.clone(),
                input.tier_hint.clone(),
                input.description.clone(),
            ),
            None => (None, None, "task".to_owned()),
        };
        let resolved = self
            .resolve_launch(
                subagent_type.as_deref(),
                tier_hint.as_deref(),
                &inputs.conversation_id,
                inputs.parent_ctx_tokens,
            )
            .await?;
        // The earlier attempt's output rides as marked context, bounded however long it was.
        let earlier = match self.spool.read_file_tail(&done.spool_id, 256 * 1024).await {
            Ok((text, total)) if total as usize > text.len() => {
                format!("[earlier output omitted]\n{text}")
            }
            Ok((text, _)) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return Err(refused("Cannot inherit the earlier attempt's output.")),
        };
        let framed = if earlier.is_empty() {
            prompt.to_owned()
        } else {
            format!(
                "<predecessor-transcript>\n{earlier}\n</predecessor-transcript>\n\n\
                 Follow-up request:\n{prompt}"
            )
        };
        let built = self.build_launch(resolved, &framed, inputs)?;
        let prior: &(dyn std::any::Any + Send + Sync) = &done.funding;
        let funding = match self.runner.preflight_owned(call, &built.spec, Some(prior)) {
            Ok(funding) => match funding.downcast::<OwnedFunding>() {
                Ok(funding) => *funding,
                Err(_) => return Err(launch_refused(OwnedRefusal::Host)),
            },
            Err(refusal) => return Err(launch_refused(refusal)),
        };
        let permit = lineage
            .reserve(1)
            .ok()
            .and_then(|mut permits| permits.pop())
            .ok_or_else(|| launch_refused(OwnedRefusal::Lineage))?;
        let key = match owned.open_follow_up(
            &call.owner,
            &format!("follow-up: {description}"),
            lineage.clone(),
        ) {
            Ok(key) => key,
            Err(refusal) => {
                permit.refund_pre_effect();
                return Err(launch_refused(refusal));
            }
        };
        Ok(SuccessorJob {
            owner: call.owner.clone(),
            spec: built.spec,
            funding,
            permit,
            lineage,
            namespace: done.namespace.renewed(),
            attempt: AgentId::new(),
            park: ParkSlot::new(),
            note: LedgerNote {
                conversation_id: inputs.conversation_id.clone(),
                routed: built.routed,
                prompt_len: prompt.len(),
                model: built.effective_model,
                tier: built.tier,
                parent_ctx_tokens: inputs.parent_ctx_tokens,
            },
            key,
            alias: done.alias.clone(),
            previous: done.attempt.clone(),
            cancel: call.session_cancel.child_token(),
            conversation_id: inputs.conversation_id.clone(),
            room: crate::infrastructure::runtime::room_dispatch::current(),
        })
    }

    /// Q-6 AC3: the per-call context in the input JSON is written only by
    /// `CompositeToolsetAdapter::invoke_subagent` from the call's own invocation.
    /// Reads and removes it, so it never reaches the tool payload.
    fn take_call_inputs(
        input: &mut serde_json::Value,
        conversation_override: Option<&str>,
    ) -> Result<CallInputs, ToolResult> {
        let parent_ctx_tokens = input
            .get("__parent_ctx_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;
        let parent_trace: Option<TraceContext> = input
            .get("__parent_trace")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        // Story 22.5: the parent turn's requested effort, written only by the composite adapter.
        let parent_effort = input
            .get("__parent_effort")
            .and_then(|v| v.as_str())
            .and_then(|v| {
                v.parse::<crate::domain::models::reasoning::Reasoning>()
                    .ok()
            })
            .unwrap_or_default();
        // Story 19.28 review (P4): the parent restrictions are security-bearing,
        // so a rail that is PRESENT but unreadable must fail closed. `.ok()`
        // silently degraded a malformed payload to `None`, and `None` means
        // *no narrowing at all* — the child would launch wider than its parent
        // on a deserialization error. Absent/`null` still means "this turn
        // carries no such restriction", which is the proven-correct case for
        // ACP, the daemon and `rustain ask`. Story 19.29: both axes ride ONE
        // parser (`take_from_rail`, shared with `propose_plan`).
        let parent = match crate::domain::models::DelegationRestrictions::take_from_rail(input) {
            Ok(parent) => parent,
            Err(error) => {
                tracing::error!(
                    %error,
                    "Refusing delegation: parent restriction present but unreadable"
                );
                return Err(refused(format!(
                    "Subagent launch refused: the parent's {} restriction could not be read, so the child cannot be proven no wider than its parent ({error})",
                    error.axis.label()
                )));
            }
        };
        let conversation_id = input.get("__conversation_id").and_then(|v| v.as_str());
        let conversation_id = conversation_override
            .or(conversation_id)
            .unwrap_or("")
            .to_owned();
        // Remove internal fields before they pollute the tool payload
        let _ = input.as_object_mut().map(|m| {
            m.remove("__parent_ctx_tokens");
            m.remove("__parent_trace");
            m.remove("__parent_effort");
            m.remove("__conversation_id");
        });
        Ok(CallInputs {
            parent_ctx_tokens,
            parent_trace,
            parent_effort,
            parent,
            conversation_id,
        })
    }

    /// Agent definition, model, route and the parent-context budget guard of one
    /// launch; shared by the blocking call and every background member.
    async fn resolve_launch(
        &self,
        subagent_type: Option<&str>,
        tier_hint: Option<&str>,
        conversation_id: &str,
        parent_ctx_tokens: u32,
    ) -> Result<ResolvedLaunch, ToolResult> {
        // 2. Resolve agent definition
        // A gated host's worker is always its own restricted one: a named agent is not offered.
        let agent_def = if self.launch_gate.is_some() {
            let mut def = daemon_worker_def(self.commands_withheld);
            // A profile may only narrow what the worker holds (replay confinement).
            if let Some(leaf) = &self.leaf_tools {
                def.allowed_tools = Some(match def.allowed_tools.take() {
                    Some(held) => held
                        .into_iter()
                        .filter(|tool| leaf.contains(tool))
                        .collect(),
                    None => leaf.clone(),
                });
            }
            def
        } else if let Some(stype) = subagent_type {
            let guard = self.agent_registry.read().await;
            guard.find(stype).cloned().unwrap_or_else(|| {
                tracing::warn!(subagent_type = %stype, "Agent definition not found — falling back to default worker");
                crate::domain::models::agent::AgentDef::default_worker()
            })
        } else {
            crate::domain::models::agent::AgentDef::default_worker()
        };

        // 3. Resolve model via tier router (Story 7.1c)
        let (effective_model, tier) = resolve_model(self.model_router.as_ref(), tier_hint).await;

        let model_route = self
            .child_route(&agent_def, &effective_model, conversation_id)
            .map_err(refused)?;
        let (budget_provider, budget_model) = match &model_route {
            Some(route) => (
                route.targets[0].provider.clone(),
                route.targets[0].model.clone(),
            ),
            None => (
                self.model_router.active_delegate_id(),
                effective_model.clone(),
            ),
        };

        // 4. Budget guard (P3 fix: uses per-invocation context, not shared state)
        if parent_ctx_tokens > 0 {
            let context_window = self
                .model_router
                .get_model(&budget_provider, &budget_model)
                .map(|m| m.context_window)
                .unwrap_or(200_000);
            let parent_remaining = context_window.saturating_sub(parent_ctx_tokens);
            if parent_ctx_tokens > parent_remaining / 2 {
                return Err(refused(format!(
                    "Subagent launch rejected: parent context ({} tokens) exceeds 50% of remaining budget ({} tokens).",
                    parent_ctx_tokens, parent_remaining
                )));
            }
        }
        Ok(ResolvedLaunch {
            agent_def,
            effective_model,
            tier,
            model_route,
        })
    }

    /// The launch spec of one child, with its route pinned; refused when the
    /// child would be an isolated direct task this host cannot review.
    fn build_launch(
        &self,
        resolved: ResolvedLaunch,
        prompt: &str,
        inputs: &CallInputs,
    ) -> Result<BuiltLaunch, ToolResult> {
        let ResolvedLaunch {
            agent_def,
            effective_model,
            tier,
            model_route,
        } = resolved;
        let mut spec = LaunchSpecBuilder::from_task_tool(
            prompt,
            &agent_def,
            &effective_model,
            tier,
            inputs.parent_ctx_tokens,
            inputs.parent_trace.clone(),
            &inputs.parent,
        );
        spec.effort =
            crate::domain::models::reasoning::child_effort(inputs.parent_effort, agent_def.effort);
        let routed = model_route.is_some();
        if let Some(route) = model_route {
            spec.effective_model.clone_from(&route.targets[0].model);
            spec.model_route = Some(route);
        }

        if spec.isolated && self.isolated_direct_refused {
            return Err(refused(
                "Isolated direct tasks are unavailable with worktree isolation: \
                 their changes have no durable review path here. Run them through a \
                 fan-out, or use scratch isolation.",
            ));
        }
        Ok(BuiltLaunch {
            spec,
            routed,
            effective_model,
            tier,
        })
    }

    /// Launch one child counted under the launching session, with `ctx` (when
    /// there is one) available to the runner's entry.
    async fn launch_child(
        &self,
        spec: AgentLaunchSpec,
        cancel: CancellationToken,
        attempt: AgentId,
        conversation_id: &str,
        ctx: Option<LaunchContext>,
    ) -> Result<crate::domain::models::TaskHandle, SubagentError> {
        start_child(
            &self.runner,
            spec,
            cancel,
            attempt,
            conversation_id,
            ctx,
            None,
        )
        .await
    }

    /// The launch scope of a blocking task. Operator work is ordinary; work
    /// driven by a result spends one unit of its lineage first, or is refused.
    fn blocking_launch_context(
        call: Option<&OwnedCall>,
    ) -> Result<Option<LaunchContext>, ToolResult> {
        let reserved = match call {
            Some(call) => call.origin.reserve_launches(1),
            // A child of counted work carries its origin into the call (never as an
            // inherited task-local); a call with no origin at all is an ordinary launch.
            None => match crate::domain::ports::LAUNCH_ORIGIN
                .try_with(|origin| origin.reserve_launches(1))
            {
                Ok(reserved) => reserved,
                Err(_) => return Ok(None),
            },
        };
        match reserved {
            Ok(mut contexts) => Ok(contexts.pop()),
            Err(refusal) => Err(launch_refused(refusal)),
        }
    }

    /// Start every member of a background batch under the owner's supervision,
    /// or none: the whole batch is validated, preflighted and funded before the
    /// first child is spawned.
    async fn invoke_background(
        &self,
        batch: BackgroundBatch,
        mut input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
    ) -> Result<ToolResult, CapabilityError> {
        let (Some(owned), Some(call)) = (self.owned.as_ref(), call) else {
            return Ok(refused("Background tasks are not available."));
        };
        if let Err(reason) = owned.validate_batch(&batch, call) {
            return Ok(refused(reason));
        }
        if cancel.is_cancelled() || call.session_cancel.is_cancelled() {
            return Ok(refused("Background launch cancelled."));
        }
        if let Err(err) = self
            .validate_grant(&call.grant, CapabilityFlag::Spawn)
            .await
        {
            return Ok(refused(format!(
                "Subagent launch rejected by authority: {err}"
            )));
        }
        let mut inputs = match Self::take_call_inputs(&mut input, None) {
            Ok(inputs) => inputs,
            Err(refusal) => return Ok(refusal),
        };
        inputs.parent = call.restrictions.clone();
        let lineage = match Self::call_lineage(owned, call) {
            Ok(lineage) => lineage,
            Err(refusal) => return Ok(refusal),
        };
        // The owner's results need a way back before anything starts.
        if let Err(refusal) = owned.ensure_delivery(&call.owner).await {
            return Ok(launch_refused(refusal));
        }

        let mut prepared = Vec::with_capacity(batch.members.len());
        let mut notes = Vec::with_capacity(batch.members.len());
        for member in &batch.members {
            let resolved = match self
                .resolve_launch(
                    member.subagent_type.as_deref(),
                    member.tier_hint.as_deref(),
                    &inputs.conversation_id,
                    inputs.parent_ctx_tokens,
                )
                .await
            {
                Ok(resolved) => resolved,
                Err(refusal) => return Ok(refusal),
            };
            let built = match self.build_launch(resolved, &member.prompt, &inputs) {
                Ok(built) => built,
                Err(refusal) => return Ok(refusal),
            };
            let funding = match self.runner.preflight_owned(call, &built.spec, None) {
                Ok(funding) => match funding.downcast::<OwnedFunding>() {
                    Ok(funding) => *funding,
                    Err(_) => return Ok(launch_refused(OwnedRefusal::Host)),
                },
                Err(refusal) => return Ok(launch_refused(refusal)),
            };
            notes.push(LedgerNote {
                conversation_id: inputs.conversation_id.clone(),
                routed: built.routed,
                prompt_len: member.prompt.len(),
                model: built.effective_model,
                tier: built.tier,
                parent_ctx_tokens: inputs.parent_ctx_tokens,
            });
            prepared.push((member, built.spec, funding));
        }

        // Slots and work are reserved for the whole batch before the first spawn.
        let mut slots = match owned.reserve_slots(call, notes) {
            Ok(slots) => slots,
            Err(refusal) => return Ok(launch_refused(refusal)),
        };
        let permits = match lineage.reserve(slots.len()) {
            Ok(permits) => permits,
            Err(refusal) => {
                owned.release_slots(&slots);
                return Ok(launch_refused(refusal));
            }
        };
        // The declared members are registered, in order, before the first one starts.
        let descriptions: Vec<&str> = batch
            .members
            .iter()
            .map(|member| member.description.as_str())
            .collect();
        let opened = owned.open_batch(&call.owner, batch.wake, &descriptions, lineage.clone());
        let keys = match opened {
            Ok(keys) => keys,
            Err(refusal) => {
                owned.release_slots(&slots);
                for permit in permits {
                    permit.refund_pre_effect();
                }
                return Ok(launch_refused(refusal));
            }
        };
        for ((slot, key), member) in slots.iter_mut().zip(&keys).zip(&batch.members) {
            slot.member = Some(key.clone());
            slot.input = Some(member.clone());
        }

        // From here the batch runs as a task of its own: a turn cancelled while this call is
        // awaited cannot leave a reserved slot, an unadopted child or an unsealed batch behind.
        let run = LaunchRun {
            runner: Arc::clone(&self.runner),
            owned: Arc::clone(owned),
            authority: Arc::clone(&self.authority),
            call: call.clone(),
            cancel: cancel.clone(),
            lineage,
            conversation_id: inputs.conversation_id.clone(),
            room: crate::infrastructure::runtime::room_dispatch::current(),
            keys,
            work: prepared
                .into_iter()
                .zip(slots.into_iter().zip(permits))
                .map(|((member, spec, funding), (slot, permit))| LaunchItem {
                    description: member.description.clone(),
                    spec,
                    funding,
                    slot,
                    permit,
                })
                .collect(),
        };
        let report = match tokio::spawn(run.run()).await {
            Ok(report) => report,
            Err(_) => return Ok(launch_refused("the launch did not finish")),
        };
        let LaunchReport {
            started,
            stopped,
            unstarted,
        } = report;
        if started.is_empty() {
            return Ok(launch_refused(
                stopped.unwrap_or_else(|| "nothing was started".into()),
            ));
        }
        let mut content = format!(
            "Started {} background task(s); wake: {}.",
            started.len(),
            match batch.wake {
                WakeMode::Each => "each",
                WakeMode::All => "all",
            }
        );
        for (handle, description) in &started {
            content.push_str(&format!("\n- {handle}: {description}"));
        }
        content.push_str(&format!(
            "\nA task that completes keeps its handle for {KEEP_MINUTES} minutes after its result \
             is delivered: follow up within {KEEP_MINUTES} minutes (task with task_id and \
             prompt), or its slot is freed."
        ));
        if let Some(reason) = stopped {
            content.push_str(&format!(
                "\nNot started ({} task(s)): {reason}",
                unstarted + 1
            ));
        }
        Ok(ToolResult {
            tool_use_id: String::new(),
            content,
            is_error: false,
            images: Vec::new(),
        })
    }

    async fn invoke_task(
        &self,
        mut input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
        #[cfg(feature = "session-visit")] visit_root: Option<&str>,
        #[cfg(feature = "session-visit")] capture: &mut TaskCapture,
    ) -> Result<ToolResult, CapabilityError> {
        if let Err(err) = self
            .validate_authority(CapabilityFlag::Spawn, &AgentId::root())
            .await
        {
            return Ok(ToolResult {
                tool_use_id: String::new(),
                content: format!("Subagent launch rejected by authority: {err}"),
                is_error: true,
                images: Vec::new(),
            });
        }
        #[cfg(feature = "session-visit")]
        let conversation_override = visit_root;
        #[cfg(not(feature = "session-visit"))]
        let conversation_override = None;
        let inputs = match Self::take_call_inputs(&mut input, conversation_override) {
            Ok(inputs) => inputs,
            Err(refusal) => return Ok(refusal),
        };
        let parent_ctx_tokens = inputs.parent_ctx_tokens;
        let conversation_id = inputs.conversation_id.clone();

        // 1. Parse input
        let description = input
            .get("description")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CapabilityError::InvocationFailed("subagent".into(), "Missing 'description'".into())
            })?;
        let prompt = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CapabilityError::InvocationFailed("subagent".into(), "Missing 'prompt'".into())
            })?;
        let subagent_type = input.get("subagent_type").and_then(|v| v.as_str());
        let task_id_opt = input
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let tier_hint = input.get("tier_hint").and_then(|v| v.as_str());
        let _ = description;

        let resolved = match self
            .resolve_launch(
                subagent_type,
                tier_hint,
                &conversation_id,
                parent_ctx_tokens,
            )
            .await
        {
            Ok(resolved) => resolved,
            Err(refusal) => return Ok(refusal),
        };

        // 6. Resume by task_id if applicable (P2 fix: cleanup on resume; P7 fix: key by user task_id)
        if let Some(task_id) = &task_id_opt {
            let running_guard = self.running_tasks.read().await;
            if let Some(running) = running_guard.get(task_id) {
                let agent_id = running.agent_id.clone();
                let generated_task_id = running.generated_task_id.clone();
                drop(running_guard);

                let mut rx = match self.registry.status_rx(&agent_id).await {
                    Some(rx) => rx,
                    None => {
                        // P2 fix: clean up stale entry
                        self.running_tasks.write().await.remove(task_id);
                        return Ok(ToolResult {
                            tool_use_id: String::new(),
                            content: format!(
                                "Task '{}' is tracked but no longer in registry — it may have been evicted",
                                task_id
                            ),
                            is_error: true,
                            images: Vec::new(),
                        });
                    }
                };

                let last_status = loop {
                    if rx.changed().await.is_err() {
                        break crate::domain::models::NodeState::Failed;
                    }
                    let status = *rx.borrow();
                    if matches!(
                        status,
                        crate::domain::models::NodeState::Completed
                            | crate::domain::models::NodeState::Failed
                            | crate::domain::models::NodeState::Cancelled
                    ) {
                        break status;
                    }
                };

                let is_error = !matches!(last_status, crate::domain::models::NodeState::Completed);
                let content = match self.spool.read_tail(&generated_task_id, 8192).await {
                    Ok(text) if !text.is_empty() => text,
                    Ok(_) => {
                        if is_error {
                            format!("Subagent terminated with status: {:?}", last_status)
                        } else {
                            "(subagent completed with no output)".into()
                        }
                    }
                    Err(e) => {
                        tracing::warn!(task_id = %generated_task_id, error = %e, "Failed to read spool tail during resume");
                        if is_error {
                            format!("Subagent failed and spool tail unreadable: {}", e)
                        } else {
                            format!("Subagent completed but spool tail unreadable: {}", e)
                        }
                    }
                };

                // P2 fix: clean up running task entry on resume completion
                self.running_tasks.write().await.remove(task_id);

                // D2: check for structured JSON bypass
                let final_content =
                    apply_structured_json_bypass(&content, &generated_task_id, &self.spool).await;

                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: final_content,
                    is_error,
                    images: Vec::new(),
                });
            }
        }

        let predecessor = match &task_id_opt {
            Some(alias) => self.predecessor_for_alias(alias).await,
            None => None,
        };
        let inherited_prompt = if let Some(previous) = &predecessor {
            match self.spool.read_full(&previous.generated_task_id).await {
                Ok(transcript) if !transcript.is_empty() => format!(
                    "<predecessor-transcript>\n{transcript}\n</predecessor-transcript>\n\n\
                     Follow-up request:\n{prompt}"
                ),
                Ok(_) => prompt.to_string(),
                Err(error) => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: format!("Cannot inherit predecessor transcript: {error}"),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
            }
        } else {
            prompt.to_string()
        };
        let BuiltLaunch {
            spec,
            routed,
            effective_model,
            tier,
        } = match self.build_launch(resolved, &inherited_prompt, &inputs) {
            Ok(built) => built,
            Err(refusal) => return Ok(refusal),
        };

        // Story 26.11: the host's last word, immediately before anything starts. The claim
        // lives until the child has settled (or this call is dropped).
        let (claim, tainted) = match self.admit_start().await {
            Ok(admitted) => admitted,
            Err(refusal) => return Ok(refusal),
        };
        // The host's stop cancels this child too, not only the turn that asked for it.
        let cancel = claim.bind(cancel);

        // 7. Launch
        let attempt = AgentId::new();
        #[cfg(feature = "session-visit")]
        let live_visit = match (visit_root, self.session_history.as_deref()) {
            (Some(root), Some(history)) => match history.begin(root, &attempt) {
                Ok(()) => Some(LiveVisit {
                    history,
                    root,
                    attempt: attempt.clone(),
                }),
                Err(error) => {
                    tracing::debug!(%error, "Visit capture not admitted");
                    None
                }
            },
            _ => None,
        };
        let launch_ctx = match Self::blocking_launch_context(call) {
            Ok(ctx) => ctx,
            Err(refusal) => return Ok(refusal),
        };
        // Counted under the launching session, not one shared root parent.
        let launch = self.launch_child(spec, cancel.clone(), attempt, &conversation_id, launch_ctx);
        // A gated host's worker carries the host's label (its recovery identity) and the
        // taint of the turn that launched it, set before it can run anything.
        let launched = if self.launch_gate.is_some() {
            crate::domain::ports::LAUNCH_LABEL
                .scope(
                    DAEMON_WORKER_LABEL,
                    crate::domain::ports::LAUNCH_TAINTED.scope(tainted, launch),
                )
                .await
        } else {
            launch.await
        };
        let mut handle = match launched {
            Ok(h) => h,
            Err(e) => {
                return Ok(map_subagent_error(e));
            }
        };
        let runner_node_registered = self.registry.status_rx(&handle.agent_id).await.is_some();

        let stable_alias = task_id_opt
            .clone()
            .unwrap_or_else(|| handle.task_id.clone());
        if runner_node_registered
            && let Some(previous) = &predecessor
            && let Err(error) = self
                .registry
                .link_successor(&previous.agent_id, &handle.agent_id, stable_alias.clone())
                .await
        {
            handle.cancel.cancel();
            return Ok(map_subagent_error(error));
        }

        // Track running task keyed by user-provided task_id if available (P7 fix)
        {
            let mut running_guard = self.running_tasks.write().await;
            let key = stable_alias.clone();
            running_guard.insert(
                key,
                RunningTask {
                    agent_id: handle.agent_id.clone(),
                    generated_task_id: handle.task_id.clone(),
                },
            );
        }

        // 8. Await terminal status
        let mut rx = handle.status_rx;
        let mut last_status;
        loop {
            match rx.recv().await {
                Some(s @ crate::domain::models::NodeState::Completed)
                | Some(s @ crate::domain::models::NodeState::Failed)
                | Some(s @ crate::domain::models::NodeState::Cancelled) => {
                    last_status = Some(s);
                    break;
                }
                Some(_) => continue,
                None => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: "Subagent channel closed unexpectedly".into(),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
            }
        }

        while let Ok(s) = rx.try_recv() {
            last_status = Some(s);
        }

        let settle = self.settlement();
        let terminal = settle
            .collect(
                &handle.agent_id,
                &handle.task_id,
                handle.isolation_diff_rx.take(),
                last_status,
            )
            .await;
        let (is_error, content) = (terminal.is_error, terminal.content);

        if let Err(error) = settle
            .bind_completed(
                &handle.agent_id,
                &handle.task_id,
                &stable_alias,
                predecessor.is_none(),
            )
            .await
        {
            return Ok(map_subagent_error(error));
        }

        // D2: structured JSON bypass — if the spool tail contains structured JSON,
        // return a pointer instead of the truncated tail
        let final_content =
            apply_structured_json_bypass(&content, &handle.task_id, &self.spool).await;

        // Record per-call TokenUsage to ledger (P3 fix: uses conversation_id from input)
        settle
            .record_usage(
                &LedgerNote {
                    conversation_id: conversation_id.clone(),
                    routed,
                    prompt_len: prompt.len(),
                    model: effective_model.clone(),
                    tier,
                    parent_ctx_tokens,
                },
                &content,
            )
            .await;

        #[cfg(feature = "session-visit")]
        if let Some(live) = live_visit
            && handle.agent_id == live.attempt
            && matches!(
                last_status,
                Some(crate::domain::models::NodeState::Completed)
            )
            && !cancel.is_cancelled()
        {
            use crate::domain::models::orchestration_room::VisitReport;
            let metadata = VisitReport {
                report: None,
                unstructured: true,
                attempt: Some(handle.agent_id.clone()),
                expires_at_ms: None,
            };
            match live
                .history
                .offer(live.root, &live.attempt, &final_content, metadata)
            {
                Ok(()) => capture.link = Some(VisitAttemptLink::new(handle.agent_id)),
                Err(error) => tracing::debug!(%error, "Visit result was not offered"),
            }
        }

        Ok(ToolResult {
            tool_use_id: String::new(),
            content: final_content,
            is_error,
            images: Vec::new(),
        })
    }

    /// Ask the host's gate at [`LaunchStage::BeforeStart`](crate::domain::ports::LaunchStage).
    /// A gated provider reached without the call's facts is refused: the route is unknown.
    async fn admit_start(&self) -> Result<(crate::domain::ports::LaunchClaim, bool), ToolResult> {
        use crate::domain::ports::{LAUNCH_FACTS, LaunchClaim, LaunchStage};
        let Some(gate) = &self.launch_gate else {
            return Ok((LaunchClaim::none(), false));
        };
        let Ok(facts) = LAUNCH_FACTS.try_with(Clone::clone) else {
            return Err(launch_refused(
                "the turn that made this call could not be identified",
            ));
        };
        gate.admit(&facts, LaunchStage::BeforeStart)
            .await
            .map(|claim| (claim, facts.tainted))
            .map_err(|refusal| launch_refused(refusal.0))
    }

    async fn invoke_read_task_output(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
    ) -> Result<ToolResult, CapabilityError> {
        let task_id = input
            .get("task_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CapabilityError::InvocationFailed("subagent".into(), "Missing 'task_id'".into())
            })?;
        let range = input.get("range").and_then(|v| v.as_str());
        // Classify before anything is looked up, stat'ed or read.
        if ProtectedNamespace::is_reserved(task_id) {
            return self.read_protected(task_id, range, cancel, call).await;
        }
        if names_a_path(task_id) {
            return Ok(refused(format!("Invalid task id '{task_id}'")));
        }
        if let Err(err) = self
            .validate_authority(CapabilityFlag::ReadFs, &AgentId::root())
            .await
        {
            return Ok(refused(format!(
                "Task output read rejected by authority: {err}"
            )));
        }
        self.read_spool(task_id, task_id, range, cancel).await
    }

    /// Output of an owned child, served only to its owner: the exact incarnation
    /// of the launching session, the grant it launched under, and a grant that
    /// still allows reading. Any other caller, id or state is the same denial.
    async fn read_protected(
        &self,
        task_id: &str,
        range: Option<&str>,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
    ) -> Result<ToolResult, CapabilityError> {
        let (Some(owned), Some(call)) = (self.owned.as_ref(), call) else {
            return Ok(refused(PROTECTED_DENIAL));
        };
        if self
            .validate_grant(&call.grant, CapabilityFlag::ReadFs)
            .await
            .is_err()
        {
            return Ok(refused(PROTECTED_DENIAL));
        }
        let Some(spool_id) = owned.authorize(&call.owner, &call.grant.id, task_id) else {
            if owned.was_expired(&call.owner, &call.grant.id, task_id) {
                return Ok(refused(EXPIRED_TEXT));
            }
            return Ok(refused(PROTECTED_DENIAL));
        };
        // What a restricted child wrote is foreign to the turn that reads it: when that turn
        // is a result-driven wake, its lineage stops being the operator's own.
        if let WorkOrigin::Result(Some(reader)) = &call.origin {
            owned.carry_restriction(&call.owner, &call.grant.id, task_id, reader);
        }
        self.read_spool(&spool_id, task_id, range, cancel).await
    }

    /// Read `spool_id` whole or by byte range; `shown` is the name reported back.
    async fn read_spool(
        &self,
        spool_id: &str,
        shown: &str,
        range: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<ToolResult, CapabilityError> {
        // P11 fix: distinguish not-found from empty by checking file existence first
        let content = if let Some(range_str) = range {
            let (offset, len) = parse_byte_range(range_str)?;
            if cancel.is_cancelled() {
                return Ok(refused("Read cancelled"));
            }
            match self.spool.pread(spool_id, offset, len).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(refused(format!(
                        "Task '{}' not found (no spool file)",
                        shown
                    )));
                }
                Err(e) => {
                    return Ok(refused(format!("Failed to read task output: {}", e)));
                }
            }
        } else {
            if cancel.is_cancelled() {
                return Ok(refused("Read cancelled"));
            }
            match self.spool.read_full(spool_id).await {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(refused(format!(
                        "Task '{}' not found (no spool file)",
                        shown
                    )));
                }
                Err(e) => {
                    return Ok(refused(format!("Failed to read task output: {}", e)));
                }
            }
        };

        Ok(ToolResult {
            tool_use_id: String::new(),
            content,
            is_error: false,
            images: Vec::new(),
        })
    }

    /// Validate `want` against the grant an owned call carries, scoped to the
    /// agent the grant belongs to.
    async fn validate_grant(
        &self,
        grant: &CapabilityToken,
        want: CapabilityFlag,
    ) -> Result<(), crate::domain::ports::AuthorityError> {
        grant_valid(&self.authority, grant, want).await
    }

    async fn validate_authority(
        &self,
        want: CapabilityFlag,
        scope: &AgentId,
    ) -> Result<(), crate::domain::ports::AuthorityError> {
        let authority = self.authority.read().await.clone();
        if let Some((authority, token)) = authority {
            authority.validate(&token, &want, scope).await
        } else {
            // Fail-closed (P6): admitting when unconfigured is a security hole.
            // Production always binds authority via set_authority at startup.
            Err(crate::domain::ports::AuthorityError::Denied { flag: want })
        }
    }

    async fn invoke_legacy_agent(
        &self,
        id: &CapabilityId,
        input: serde_json::Value,
        cancel: CancellationToken,
        call: Option<&OwnedCall>,
    ) -> Result<ToolResult, CapabilityError> {
        // Legacy per-agent dispatch: treat as a task with subagent_type = agent name
        let mut task_input = input;
        if task_input.get("subagent_type").is_none() {
            task_input["subagent_type"] = serde_json::json!(id.tool);
        }
        // Legacy agent schemas advertise only `prompt` (see discover(), ~:143-160);
        // supply a default `description` so the shared `invoke_task` validator
        // passes. The agent name is a faithful short label for the task.
        if task_input.get("description").is_none() {
            task_input["description"] = serde_json::json!(id.tool);
        }
        self.dispatch_task(task_input, cancel, call, None).await
    }
}

/// Story 10.7 — resolve effective model and tier via the Story 7.1c router.
/// P4 fix: filter candidate models by tier-appropriate naming conventions.
async fn resolve_model(
    router: &dyn crate::domain::ports::ProviderInfoPort,
    tier_hint: Option<&str>,
) -> (String, crate::domain::models::ModelTier) {
    let target_tier = match tier_hint {
        Some("cheap" | "CheapAgentic") => crate::domain::models::ModelTier::CheapAgentic,
        Some("flagship" | "Flagship") => crate::domain::models::ModelTier::Flagship,
        _ => crate::domain::models::ModelTier::CheapAgentic,
    };

    let active_provider = router.active_delegate_id();
    let models = router.list_models_by_provider(&active_provider);

    let is_tier_match = |model_id: &str| -> bool {
        let lower = model_id.to_lowercase();
        match target_tier {
            crate::domain::models::ModelTier::Flagship => {
                lower.contains("opus") || lower.contains("flagship") || lower.contains("gpt-4")
            }
            crate::domain::models::ModelTier::CheapAgentic => {
                lower.contains("sonnet")
                    || lower.contains("haiku")
                    || lower.contains("cheap")
                    || lower.contains("mini")
                    || lower.contains("flash")
            }
        }
    };

    if !models.is_empty() {
        if let Some(matching) = models.iter().find(|m| is_tier_match(&m.model_id)) {
            return (matching.model_id.clone(), target_tier);
        }
        return (models[0].model_id.clone(), target_tier);
    }

    for provider in router.list_providers() {
        let provider_models = router.list_models_by_provider(&provider.provider_id);
        if let Some(matching) = provider_models.iter().find(|m| is_tier_match(&m.model_id)) {
            return (matching.model_id.clone(), target_tier);
        }
        if let Some(first) = provider_models.first() {
            return (first.model_id.clone(), target_tier);
        }
    }

    let default_model = "claude-sonnet-4-20250514".to_string();
    (default_model, target_tier)
}

/// Story 23.6: fork/join spokes follow the `task` tool's selection rule. An
/// explicit model (the spoke's own, or the resolved definition's) wins, then the
/// role mapping for the definition's own name, then the tier default. A pinned
/// spoke only gains a route when its exact (provider, model) pair has an
/// authorized chain; an unknown definition resolves like the default worker, so
/// no role entry can capture a label or a name that is not a real definition.
#[async_trait]
impl crate::domain::services::launch_spec_builder::SpokeRouter for SubagentProvider {
    async fn route_spoke(
        &self,
        spec: &mut AgentLaunchSpec,
        session_id: &str,
    ) -> Result<(), String> {
        let definition = match spec.agent_definition.as_deref() {
            Some(name) => self.agent_registry.read().await.find(name).cloned(),
            None => None,
        }
        .unwrap_or_else(crate::domain::models::agent::AgentDef::default_worker);
        // The definition's own allowances and denials narrow the spec's policy.
        spec.tools_allow = crate::domain::services::launch_spec_builder::narrow_tool_policy(
            &spec.tools_allow,
            &definition.tool_policy(),
        );
        let pinned = !spec.effective_model.is_empty();
        let explicit = if pinned {
            Some(spec.effective_model.clone())
        } else {
            definition.model.clone()
        };
        let fallback = match &explicit {
            Some(model) => model.clone(),
            // An unpinned spoke without a model of its own runs on the operator's
            // default model (what a pinned `/fanout` leaf used to carry), else the
            // tier default.
            None => match self.failover.default_model() {
                Some(model) => model,
                None => {
                    let hint = match spec.tier {
                        crate::domain::models::ModelTier::Flagship => "flagship",
                        crate::domain::models::ModelTier::CheapAgentic => "cheap",
                    };
                    resolve_model(self.model_router.as_ref(), Some(hint))
                        .await
                        .0
                }
            },
        };
        match self.route_for(&definition.name, explicit.as_deref(), &fallback, session_id) {
            Ok(Some(route)) => {
                spec.effective_model.clone_from(&route.targets[0].model);
                spec.model_route = Some(route);
                Ok(())
            }
            Ok(None) => {
                spec.effective_model = fallback;
                Ok(())
            }
            Err(refusal) => Err(refusal),
        }
    }
}

/// Map SubagentError variants to an actionable ToolResult.
fn map_subagent_error(e: crate::domain::models::SubagentError) -> ToolResult {
    let content = match e {
        crate::domain::models::SubagentError::SpawnLimitExceeded {
            kind,
            limit,
            attempted,
        } => {
            format!(
                "Spawn limit exceeded: {:?} limit={}, attempted={}",
                kind, limit, attempted
            )
        }
        crate::domain::models::SubagentError::PolicyWidensParent { .. } => {
            "Subagent sandbox policy would widen parent policy".into()
        }
        crate::domain::models::SubagentError::ParentContextBudgetExceeded { .. } => {
            "Parent context budget exceeded".into()
        }
        crate::domain::models::SubagentError::Panicked(ref msg) => {
            format!("Subagent panicked: {}", msg)
        }
        crate::domain::models::SubagentError::FanOutRefused {
            scope,
            limit,
            attempt,
        } => format!(
            "Subagent not started: {scope} live-child cap of {limit} reached (attempt {attempt})"
        ),
        crate::domain::models::SubagentError::Cancelled => "Subagent cancelled".into(),
        crate::domain::models::SubagentError::NonIsolatedNestedLaunchRefused => {
            "Nested non-isolated launch refused from isolated parent".into()
        }
        crate::domain::models::SubagentError::Internal(ref msg) => {
            format!("Subagent internal error: {}", msg)
        }
    };
    ToolResult {
        tool_use_id: String::new(),
        content,
        is_error: true,
        images: Vec::new(),
    }
}

/// D2 (AC-10-7-10): Detect structured JSON in the spool tail and return a pointer
/// instead of the truncated content when structured JSON is detected.
async fn apply_structured_json_bypass(
    tail_content: &str,
    task_id: &str,
    spool: &crate::infrastructure::subagent::SubagentSpool,
) -> String {
    let trimmed = tail_content.trim();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return tail_content.to_string();
    }
    if serde_json::from_str::<serde_json::Value>(trimmed).is_err() {
        return tail_content.to_string();
    }
    let full_size = match spool.read_full(task_id).await {
        Ok(full) => full.len(),
        Err(_) => return tail_content.to_string(),
    };
    if full_size > 8192 {
        format!(
            "📄 Structured output ({} bytes) — use read_task_output(task_id='{}') to retrieve full payload.",
            full_size, task_id
        )
    } else {
        tail_content.to_string()
    }
}

/// P8 fix: Parse a byte range string using HTTP byte-range semantics.
/// "0-1024" means bytes at offsets 0 through 1024 inclusive (1025 bytes).
/// "1024-" means from offset 1024 to end (defaults to 64 KB).
fn parse_byte_range(s: &str) -> Result<(u64, usize), CapabilityError> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 2 {
        return Err(CapabilityError::InvocationFailed(
            "subagent".into(),
            format!(
                "Invalid range format: '{}' (expected 'start-end' or 'start-')",
                s
            ),
        ));
    }
    let start: u64 = parts[0].parse().map_err(|_| {
        CapabilityError::InvocationFailed(
            "subagent".into(),
            format!("Invalid range start: '{}'", parts[0]),
        )
    })?;
    let len: usize = if parts[1].is_empty() {
        64 * 1024
    } else {
        let end: u64 = parts[1].parse().map_err(|_| {
            CapabilityError::InvocationFailed(
                "subagent".into(),
                format!("Invalid range end: '{}'", parts[1]),
            )
        })?;
        if end < start {
            return Err(CapabilityError::InvocationFailed(
                "subagent".into(),
                format!("Range end ({}) must be >= start ({})", end, start),
            ));
        }
        (end - start + 1) as usize
    };
    Ok((start, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_byte_range_closed() {
        let (offset, len) = parse_byte_range("0-1024").unwrap();
        assert_eq!(offset, 0);
        assert_eq!(len, 1025); // P8: 0-1024 inclusive = 1025 bytes
    }

    #[test]
    fn parse_byte_range_open() {
        let (offset, len) = parse_byte_range("1024-").unwrap();
        assert_eq!(offset, 1024);
        assert_eq!(len, 64 * 1024);
    }

    #[test]
    fn parse_byte_range_invalid() {
        assert!(parse_byte_range("abc").is_err());
    }

    #[test]
    fn parse_byte_range_end_before_start() {
        assert!(parse_byte_range("100-50").is_err());
    }

    #[test]
    fn live_failover_source_reads_the_current_snapshot_at_each_call() {
        let mut config = crate::domain::models::AppConfig::default();
        let swap = Arc::new(arc_swap::ArcSwap::from_pointee(config.clone()));
        let source = FailoverSource::Live {
            config: swap.clone(),
            built: Some(destination_table(&swap.load().provider)),
        };
        assert!(source.read(|failover, capped| failover.is_empty() && !capped));

        config.failover.roles.insert(
            "search".into(),
            crate::domain::models::ModelTarget::new("cheap", "m1"),
        );
        config.budget.daily_limit_usd = Some(5.0);
        swap.store(Arc::new(config));
        assert!(
            source.read(|failover, capped| { failover.role_target("search").is_some() && capped })
        );
    }

    #[test]
    fn a_route_is_refused_once_its_provider_entry_changed_after_startup() {
        use crate::domain::models::{ModelTarget, ProviderConfig};
        let entry: ProviderConfig = serde_json::from_value(serde_json::json!({
            "provider_id": "cheap", "model_id": "m1", "api_key_env": "K"
        }))
        .expect("a minimal provider entry");
        let mut config = crate::domain::models::AppConfig::default();
        config.provider.insert("cheap".into(), entry);
        let swap = Arc::new(arc_swap::ArcSwap::from_pointee(config.clone()));
        let source = FailoverSource::Live {
            config: swap.clone(),
            built: Some(destination_table(&config.provider)),
        };
        let targets = [ModelTarget::new("cheap", "m1")];
        assert!(source.entries_match_dispatch(&targets));
        // A built-in (configured on neither side) is not a reloadable entry.
        assert!(source.entries_match_dispatch(&[ModelTarget::new("builtin", "m")]));

        // An unrelated edit (discovery TTL) does not change the destination.
        let mut ttl = config.clone();
        ttl.provider
            .get_mut("cheap")
            .expect("entry")
            .cache_ttl_seconds = 1;
        swap.store(Arc::new(ttl));
        assert!(source.entries_match_dispatch(&targets));

        let mut reloaded = config;
        reloaded.provider.get_mut("cheap").expect("entry").model_id = "m2".into();
        swap.store(Arc::new(reloaded));
        assert!(!source.entries_match_dispatch(&targets));
    }
}

#[cfg(all(test, feature = "session-visit"))]
mod visit_custody_tests {
    use super::*;
    use crate::adapters::artifact::FileSystemArtifactStore;
    use crate::adapters::authority::InProcessAuthorityProvider;
    use crate::domain::clock::SystemClock;
    use crate::domain::errors::ProviderError;
    use crate::domain::models::orchestration_room::HostBinding;
    use crate::domain::models::{
        AgentLaunchSpec, CapabilityTokenId, NodeState, ProvenanceTag, SubagentError, TaskHandle,
    };
    use crate::domain::ports::{ProviderInfoPort, StreamingProvider, SubagentRunner};
    use crate::domain::services::authority_ledger::AuthorityLedger;
    use crate::infrastructure::subagent::{NodeJournal, NodeTree, SubagentSpool};
    use tokio::sync::{mpsc, oneshot};

    /// Launches a worker that never reaches a terminal state, so the invocation stays pending.
    struct ParkedRunner {
        launched: tokio::sync::Mutex<Option<oneshot::Sender<AgentId>>>,
        open_channels: tokio::sync::Mutex<Vec<mpsc::Sender<NodeState>>>,
    }

    #[async_trait]
    impl SubagentRunner for ParkedRunner {
        async fn launch(
            &self,
            _spec: AgentLaunchSpec,
            cancel: CancellationToken,
            _parent: Option<&TaskHandle>,
            agent_id: AgentId,
        ) -> Result<TaskHandle, SubagentError> {
            let (status_tx, status_rx) = mpsc::channel(4);
            // Keep the sender alive: a closed channel would end the invocation.
            self.open_channels.lock().await.push(status_tx);
            if let Some(launched) = self.launched.lock().await.take() {
                let _ = launched.send(agent_id.clone());
            }
            Ok(TaskHandle {
                agent_id,
                status_rx,
                command_tx: mpsc::channel(1).0,
                cancel,
                task_id: "parked".into(),
                subagent_type: "parked".into(),
                spawned_at: 0,
                parent_disconnect: mpsc::unbounded_channel().0,
                yield_rx: None,
                isolation_diff_rx: None,
                effective_workspace: std::path::PathBuf::from("."),
                isolated: false,
                authority: CapabilityTokenId::root(),
                authority_token: None,
                patch_provenance: ProvenanceTag::UserOriginated,
            })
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

    /// AC2 (b): the front door `invoke_scoped` with a visit root grants a live Visit attempt at
    /// launch; dropping the pending invocation (a cancelled turn) runs `LiveVisit::drop`, which must
    /// revoke it before any result or offer exists.
    #[tokio::test]
    async fn dropping_an_interactive_task_before_its_result_revokes_the_live_grant() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(NodeJournal::open_workspace(dir.path()).await.unwrap());
        let store = Arc::new(FileSystemArtifactStore::new(dir.path()));
        let history = Arc::new(SessionHistory::new(
            journal,
            store,
            HostBinding::new("host", "workspace"),
        ));
        let (launched_tx, launched_rx) = oneshot::channel();
        let runner = Arc::new(ParkedRunner {
            launched: tokio::sync::Mutex::new(Some(launched_tx)),
            open_channels: tokio::sync::Mutex::new(Vec::new()),
        });
        let spool = Arc::new(SubagentSpool::new(dir.path().join("spool")).await.unwrap());
        let provider = SubagentProvider::new(
            runner,
            Arc::new(NodeTree::new()),
            Arc::new(tokio::sync::RwLock::new(
                crate::adapters::agent_registry::AgentRegistry::new(),
            )),
            Arc::new(NoProviders),
            spool,
        )
        .with_session_history(history.clone());
        let root_authority = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root_authority.clone(),
            Arc::new(SystemClock::default()),
        ));
        let authority = Arc::new(InProcessAuthorityProvider::new(ledger));
        provider.set_authority(authority, root_authority).await;

        let task = CapabilityId {
            protocol: "subagent".into(),
            server: String::new(),
            tool: "task".into(),
        };
        let mut invocation = Box::pin(provider.invoke_scoped(
            &task,
            serde_json::json!({"description": "parked", "prompt": "never finishes"}),
            CancellationToken::new(),
            None,
            Some("root-a"),
        ));
        let attempt = tokio::select! {
            launched = launched_rx => launched.expect("the runner launched the worker"),
            _ = &mut invocation => panic!("a parked worker must not produce a result"),
        };
        assert!(
            history.admits(&attempt),
            "the interactive launch holds a live grant"
        );
        drop(invocation);
        assert!(
            !history.admits(&attempt),
            "dropping the invocation revokes the grant"
        );
    }
}

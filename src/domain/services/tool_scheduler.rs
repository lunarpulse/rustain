//! ToolScheduler — phased pipeline (Validate → Schedule → Await Approval → Execute → Emit)
//! with a serialisable 7-state `ToolCall` discriminated-union FSM.
//!
//! # Phase legality
//!
//! Legal transition sequences:
//! - Happy path (auto-approved): `Validating → Scheduled → Executing → Success`
//! - Happy path (with approval): `Validating → Scheduled → AwaitingApproval → Executing → Success`
//! - Schema invalid: `Validating → Error` (no Scheduled emitted)
//! - Policy denial (no prompt): `Validating → Scheduled → Error`
//! - User rejection: `Validating → Scheduled → AwaitingApproval → Error`
//! - Cancellation: from any non-terminal phase → `Cancelled`
//!
//! Any other sequence is illegal and will fail the conformance test suite.

use std::sync::Arc;

use futures::stream::{FuturesOrdered, StreamExt as _};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::domain::events::ToolProgressEvent;
use crate::domain::models::hooks::{HookAdmission, HookOutcome, HookPhase, HookRequest};
use crate::domain::models::tool_call::{
    ApprovalSource, ToolCall, ToolCallRequest, ToolCallResult, ToolCallTransition,
};
use crate::domain::models::{ActiveSkill, AgentToolRestriction, SkillToolRestriction};
use crate::domain::ports::{SecurityPort, ToolSetPort};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::permission_chain;
use std::path::PathBuf;
use tokio::sync::{RwLock, mpsc};

/// Test-only changes to the invocation resumed after a real approval.
/// This never changes the authoritative pending record or its fingerprint.
#[cfg(any(test, feature = "test-instrumentation"))]
pub enum ApprovalResumeChange {
    Tool(String),
    Input(serde_json::Value),
    Source(ApprovalSource),
}

/// An opt-in effect gate for a bounded headless turn. Other callers retain
/// the scheduler's existing cancellation and admission behavior.
#[derive(Clone, Copy)]
pub(crate) struct ToolExecutionBound<'a> {
    pub(crate) deadline: Option<tokio::time::Instant>,
    pub(crate) bash_active: &'a std::sync::atomic::AtomicUsize,
}

impl ToolExecutionBound<'_> {
    fn blocked(self, cancel: &CancellationToken) -> bool {
        cancel.is_cancelled()
            || self
                .deadline
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }
}

struct BashExecutionGuard<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for BashExecutionGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// One turn's hook state (Story 23.2b, 2br): the operator's runner, the notices its phases
/// left, and the taint that arrived during the turn. It belongs to the turn, never to the
/// scheduler: a scheduler is shared by every turn of a surface (a TUI session, an ACP
/// session, a daemon), so a runner kept on it could be joined or consulted by another turn.
pub struct TurnHooks {
    runner: Arc<dyn crate::domain::ports::HookRunner>,
    /// Operator-facing notices from hook phases (a failed `after_tool` report), drained by the
    /// turn after each batch. Reported beside the tool result, never inside it.
    notes: std::sync::Mutex<Vec<String>>,
    /// Peer-derived material entered this turn's context after the batch's provenance was
    /// fixed. Monotonic for the turn; read by every later hook admission.
    tainted: std::sync::atomic::AtomicBool,
    /// The phases of the checks running now (see [`TurnHooks::run`]).
    running: std::sync::Mutex<Vec<HookPhase>>,
}

impl TurnHooks {
    pub fn new(runner: Arc<dyn crate::domain::ports::HookRunner>) -> Arc<Self> {
        Arc::new(Self {
            runner,
            notes: std::sync::Mutex::new(Vec::new()),
            tainted: std::sync::atomic::AtomicBool::new(false),
            running: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Run one check, recording it as in flight while it runs: an interruption that arrives
    /// meanwhile can then say honestly that a check was stopped before it could pass or fail.
    pub async fn run(&self, request: HookRequest) -> HookOutcome {
        struct InFlight<'a>(&'a std::sync::Mutex<Vec<HookPhase>>, HookPhase);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                let mut running = self.0.lock().unwrap();
                if let Some(at) = running.iter().position(|phase| *phase == self.1) {
                    running.swap_remove(at);
                }
            }
        }
        self.running.lock().unwrap().push(request.phase);
        let _in_flight = InFlight(&self.running, request.phase);
        let (phase, call_id) = (request.phase, request.call_id.clone());
        let outcome = self.runner.run(request).await;
        // The task's work record learns the settled outcome class (Story 24.3), never its text.
        if let Some(events) = crate::domain::ports::work_events() {
            events.hook(phase, &outcome, call_id.as_deref());
        }
        outcome
    }

    /// The phases of the checks running at this instant.
    pub fn in_flight(&self) -> Vec<HookPhase> {
        self.running.lock().unwrap().clone()
    }

    /// The turn's runner.
    pub fn runner(&self) -> &Arc<dyn crate::domain::ports::HookRunner> {
        &self.runner
    }

    /// Whether the operator registered a check for `phase`.
    pub fn is_registered(&self, phase: HookPhase) -> bool {
        self.runner.is_registered(phase)
    }

    /// Notices the hook phases left since the last call.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.lock().unwrap())
    }

    /// Record that peer-derived material has entered the turn's context.
    pub fn note_taint(&self) {
        self.tainted
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn tainted(&self) -> bool {
        self.tainted.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Whether a call that waits for approval is recorded as tainted: its turn holds text another
/// party wrote, apart from where the call came from.
///
/// A room's turn always runs on text another member wrote, so its route is `SelfOriginated`;
/// that origin already restricts the call (no standing grant answers it, see
/// `ApprovalRuntime::request_tainted`) and is not a taint of its own. What taints a room's call
/// is what the turn says apart from its route (`apart_from_route`: the context it was handed,
/// and anything that entered since) or what the hooks saw. The room fallback lifts the origin's
/// restriction for one call and never a taint (Story 28.5).
fn call_tainted(
    source: &ApprovalSource,
    provenance: crate::domain::models::ProvenanceTag,
    operators_own_wake: bool,
    apart_from_route: bool,
    hooks_tainted: bool,
) -> bool {
    if matches!(source, ApprovalSource::Room { .. }) {
        return apart_from_route || hooks_tainted;
    }
    provenance == crate::domain::models::ProvenanceTag::SelfOriginated
        && !(operators_own_wake && source.is_operators_own_wake() && !hooks_tainted)
}

/// Schedules and executes tool calls with lifecycle event broadcast.
pub struct ToolScheduler {
    security: Arc<dyn SecurityPort>,
    tools: Arc<dyn ToolSetPort>,
    events: broadcast::Sender<ToolCallTransition>,
    approval_runtime: Arc<ApprovalRuntime>,
    plan_file: RwLock<Option<PathBuf>>,
    progress_tx: RwLock<Option<mpsc::UnboundedSender<ToolProgressEvent>>>,
    /// Cleared for a run that must not write session state (`ask --dry-run`).
    publish_results: std::sync::atomic::AtomicBool,
    #[cfg(any(test, feature = "test-instrumentation"))]
    approval_resume_change: RwLock<Option<ApprovalResumeChange>>,
    #[cfg(any(test, feature = "test-instrumentation"))]
    step_observer: std::sync::OnceLock<Arc<dyn ToolStepObserver>>,
}

/// Test-only observation of the scheduler's order of events for one call: told, in order,
/// each step a call goes through (`executed`, `settled`). Installed by the host; the
/// scheduler itself keeps no record.
#[cfg(any(test, feature = "test-instrumentation"))]
pub trait ToolStepObserver: Send + Sync {
    fn step(&self, step: &str, call_id: &str, detail: &str);
}

impl ToolScheduler {
    /// Construct a new scheduler.
    ///
    /// `event_capacity` defaults to **1024** when the caller passes `0`.
    pub fn new(
        security: Arc<dyn SecurityPort>,
        tools: Arc<dyn ToolSetPort>,
        approval_runtime: Arc<ApprovalRuntime>,
        event_capacity: usize,
    ) -> Arc<Self> {
        let cap = if event_capacity == 0 {
            tracing::warn!("ToolScheduler event_capacity was 0, falling back to 1024");
            1024
        } else {
            event_capacity
        };
        let (events, _) = broadcast::channel(cap);
        Arc::new(Self {
            security,
            tools,
            events,
            approval_runtime,
            plan_file: RwLock::new(None),
            progress_tx: RwLock::new(None),
            publish_results: std::sync::atomic::AtomicBool::new(true),
            #[cfg(any(test, feature = "test-instrumentation"))]
            approval_resume_change: RwLock::new(None),
            #[cfg(any(test, feature = "test-instrumentation"))]
            step_observer: std::sync::OnceLock::new(),
        })
    }

    /// Tell `observer` each step of every call from now on. The first observer stays.
    #[cfg(any(test, feature = "test-instrumentation"))]
    pub fn set_step_observer(&self, observer: Arc<dyn ToolStepObserver>) {
        let _ = self.step_observer.set(observer);
    }

    #[cfg(any(test, feature = "test-instrumentation"))]
    fn trace_step(&self, step: &str, call_id: &str, detail: &str) {
        if let Some(observer) = self.step_observer.get() {
            observer.step(step, call_id, detail);
        }
    }

    /// Subscribe to transition events.  Receivers see events sent *after* the
    /// call to `subscribe` (standard `tokio::sync::broadcast` tail semantics).
    pub fn subscribe(&self) -> broadcast::Receiver<ToolCallTransition> {
        self.events.subscribe()
    }

    /// Fault injection at the real post-approval execution boundary, without
    /// fabricating an approval or bypassing the turn/scheduler front door.
    #[cfg(any(test, feature = "test-instrumentation"))]
    pub async fn change_next_approval_resume_for_test(&self, change: ApprovalResumeChange) {
        *self.approval_resume_change.write().await = Some(change);
    }

    /// Set the plan file path for the current conversation.
    /// Used by the turn orchestrator to thread the plan-file exception through the chain.
    pub async fn set_plan_file(&self, path: Option<PathBuf>) {
        *self.plan_file.write().await = path;
    }

    /// Set the progress channel sender for tool progress events.
    /// Story 16.9 — called at startup when `tool_progress.live_tail` is enabled.
    /// Stop handing results to the tools adapter's session store (a run that writes no
    /// session state). Oversized results then stay as the tool produced them.
    pub fn withhold_result_publication(&self) {
        self.publish_results
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub async fn set_progress_tx(&self, tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>) {
        *self.progress_tx.write().await = tx;
    }

    /// Run a batch of tool calls through the scheduler with **no** agent-side
    /// restriction and `UserOriginated` provenance.
    ///
    /// If every tool in the batch is `parallel_safe`, the calls execute
    /// concurrently via `FuturesOrdered` while preserving input order in the
    /// returned `Vec<ToolCall>`.  Otherwise the batch falls back to sequential
    /// execution.
    ///
    /// ⛔ **Not a production dispatch entry.** This hardcodes both
    /// `ProvenanceTag::UserOriginated` and `agent_restriction: None`, and
    /// `None` means *no tool restriction at all* (`check_agent_tools` opens
    /// `let restriction = restriction?`). Production dispatch has exactly three
    /// sites and all three call
    /// [`Self::schedule_with_provenance_and_restriction`] (Story 19.28 A8's
    /// census: `turn.rs`'s interleaved and ordinary branches, and the
    /// in-process child runner). This wrapper exists for the integration
    /// suites, which legitimately want an unrestricted scheduler; a production
    /// caller appearing here is the fail-open Story 17.4b R-D and Story 19.28
    /// AC5 both forbid. Behaviourally guarded at both axes:
    /// `turn_scheduler_migration::successful_a2a_result_taints_next_main_turn_dispatch`
    /// goes RED on a provenance revert, and
    /// `skill_restriction_notice::ac1_agent_allowlist_denies_bash_and_allows_read_in_yolo`
    /// goes RED on a restriction revert.
    pub async fn schedule(
        self: Arc<Self>,
        source: ApprovalSource,
        batch: Vec<ToolCallRequest>,
        cancel: CancellationToken,
        active_skills: Option<&[ActiveSkill]>,
    ) -> Vec<ToolCall> {
        let skill_restriction = active_skills.and_then(SkillToolRestriction::from_active_skills);
        self.schedule_with_provenance_and_restriction(
            source,
            batch,
            cancel,
            skill_restriction.as_ref(),
            None,
            crate::domain::models::ProvenanceTag::UserOriginated,
            None,
        )
        .await
    }

    /// Schedule calls using the caller node's derived provenance, with **no**
    /// agent-side restriction.
    ///
    /// ⛔ Not a production dispatch entry — see [`Self::schedule`] for why
    /// `agent_restriction: None` is a fail-open here and which three sites are
    /// the real perimeter.
    pub async fn schedule_with_provenance(
        self: Arc<Self>,
        source: ApprovalSource,
        batch: Vec<ToolCallRequest>,
        cancel: CancellationToken,
        active_skills: Option<&[ActiveSkill]>,
        provenance: crate::domain::models::ProvenanceTag,
    ) -> Vec<ToolCall> {
        let skill_restriction = active_skills.and_then(SkillToolRestriction::from_active_skills);
        self.schedule_with_provenance_and_restriction(
            source,
            batch,
            cancel,
            skill_restriction.as_ref(),
            None,
            provenance,
            None,
        )
        .await
    }

    /// Schedule calls with the immutable agent-side execution restriction.
    pub async fn schedule_with_provenance_and_restriction(
        self: Arc<Self>,
        source: ApprovalSource,
        batch: Vec<ToolCallRequest>,
        cancel: CancellationToken,
        skill_restriction: Option<&SkillToolRestriction>,
        agent_restriction: Option<&AgentToolRestriction>,
        provenance: crate::domain::models::ProvenanceTag,
        route: Option<crate::domain::models::turn::TurnRoute>,
    ) -> Vec<ToolCall> {
        self.schedule_with_provenance_and_restriction_until(
            source,
            batch,
            cancel,
            skill_restriction,
            agent_restriction,
            provenance,
            route,
            None,
            crate::domain::models::TaskCallContext::default(),
            None,
        )
        .await
    }

    /// The production entry: `task_context` is THIS batch's trusted parent
    /// context (Story Q-6 AC3), owned by the call so overlapping turns that
    /// share one tool adapter can never read each other's.
    pub(crate) async fn schedule_with_provenance_and_restriction_until(
        self: Arc<Self>,
        source: ApprovalSource,
        batch: Vec<ToolCallRequest>,
        cancel: CancellationToken,
        skill_restriction: Option<&SkillToolRestriction>,
        agent_restriction: Option<&AgentToolRestriction>,
        provenance: crate::domain::models::ProvenanceTag,
        route: Option<crate::domain::models::turn::TurnRoute>,
        bound: Option<ToolExecutionBound<'_>>,
        task_context: crate::domain::models::TaskCallContext,
        hooks: Option<&Arc<TurnHooks>>,
    ) -> Vec<ToolCall> {
        // Only a batch with an applicable tool hook is serialized; every other batch keeps the
        // scheduler's parallel-safe fast path.
        let tool_hooks = hooks.is_some_and(|hooks| {
            hooks.is_registered(HookPhase::BeforeTool) || hooks.is_registered(HookPhase::AfterTool)
        });
        let all_parallel = !tool_hooks
            && batch
                .iter()
                .all(|req| self.tools.is_parallel_safe(&req.tool_name));
        let skill_owned = skill_restriction.cloned();
        let agent_owned = agent_restriction.cloned();

        if all_parallel {
            let mut futures = FuturesOrdered::new();
            for req in batch {
                let s = self.clone();
                let src = source.clone();
                let c = cancel.child_token();
                let skill = skill_owned.clone();
                let agent = agent_owned.clone();
                let task_context = task_context.clone();
                let hooks = hooks.cloned();
                futures.push_back(async move {
                    s.run_one(
                        src,
                        req,
                        c,
                        skill,
                        agent,
                        provenance,
                        route,
                        bound,
                        task_context,
                        hooks,
                    )
                    .await
                });
            }
            let mut out = Vec::with_capacity(futures.len());
            while let Some(call) = futures.next().await {
                out.push(call);
            }
            out
        } else {
            let mut out = Vec::with_capacity(batch.len());
            for req in batch {
                let c = cancel.child_token();
                let call = self
                    .clone()
                    .run_one(
                        source.clone(),
                        req,
                        c,
                        skill_owned.clone(),
                        agent_owned.clone(),
                        provenance,
                        route,
                        bound,
                        task_context.clone(),
                        hooks.cloned(),
                    )
                    .await;
                out.push(call);
            }
            out
        }
    }

    /// Clean up approval requests when `ask` drops a scoped tool batch.
    /// A headless invocation owns its approval runtime and foreground source.
    pub(crate) async fn cancel_ask_approvals(&self, source: &ApprovalSource) {
        self.approval_runtime
            .cancel_by_source(
                source,
                crate::domain::services::approval_runtime::CancelReason::SourceAborted,
            )
            .await;
    }

    async fn run_one(
        self: Arc<Self>,
        source: ApprovalSource,
        req: ToolCallRequest,
        cancel: CancellationToken,
        skill_restriction: Option<SkillToolRestriction>,
        agent_restriction: Option<AgentToolRestriction>,
        provenance: crate::domain::models::ProvenanceTag,
        route: Option<crate::domain::models::turn::TurnRoute>,
        bound: Option<ToolExecutionBound<'_>>,
        task_context: crate::domain::models::TaskCallContext,
        hooks: Option<Arc<TurnHooks>>,
    ) -> ToolCall {
        #[cfg(any(test, feature = "test-instrumentation"))]
        let mut req = req;
        #[cfg(any(test, feature = "test-instrumentation"))]
        let mut source = source;
        let id = req.id.clone();
        let conversation_id = source.conversation_id().to_string();
        let now_secs = chrono::Utc::now().timestamp();

        // Phase 1: Validating
        let call = ToolCall::Validating {
            id: id.clone(),
            request: req.clone(),
            started_at: now_secs,
        };
        self.emit(&conversation_id, &call);
        if let Err(e) = self.tools.validate_input(&req.tool_name, &req.input) {
            return self.terminal(
                &conversation_id,
                ToolCall::Error {
                    id,
                    request: req,
                    error: e.to_string(),
                },
            );
        }
        if bound.map_or_else(|| cancel.is_cancelled(), |bound| bound.blocked(&cancel)) {
            return self.terminal(
                &conversation_id,
                ToolCall::Cancelled {
                    id,
                    request: req.clone(),
                    reason: "pre-schedule".into(),
                },
            );
        }

        // Phase 2: Scheduled
        let call = ToolCall::Scheduled {
            id: id.clone(),
            request: req.clone(),
        };
        self.emit(&conversation_id, &call);

        // Story 26.11: a call the host refuses by its route alone is never offered to anyone.
        if let Some(error) = self.tools.refusal_before_approval(&req.tool_name, route) {
            return self.terminal(
                &conversation_id,
                ToolCall::Error {
                    id,
                    request: req,
                    error,
                },
            );
        }

        // Phase 3: Permission chain check
        let plan_file = tokio::select! {
            file = self.plan_file.read() => file.clone(),
            _ = cancel.cancelled() => {
                return self.terminal(&conversation_id, ToolCall::Cancelled {
                    id, request: req, reason: "cancelled-during-policy".into(),
                });
            }
        };
        // Unattended work (a cron or channel turn), and a turn whose history holds another
        // surface's text, is answered by no standing grant.
        let unattended = task_context.bar_standing_grants
            || matches!(
                route,
                Some(
                    crate::domain::models::turn::TurnRoute::Cron
                        | crate::domain::models::turn::TurnRoute::Channel
                )
            );
        // What the tool of this call must know of it (Story 26.11): the turn's taint, and below
        // the writer lease that decides it.
        let call_taint = task_context.bar_standing_grants
            || call_tainted(
                &source,
                provenance,
                task_context.operators_own_wake,
                task_context.taint_apart_from_route,
                hooks.as_ref().is_some_and(|h| h.tainted()),
            );
        let mut decided_lease = None;
        let decision_fut = permission_chain::check_with_source_and_provenance_and_restriction(
            self.security.as_ref(),
            &req.tool_name,
            &req.input,
            skill_restriction.as_ref(),
            agent_restriction.as_ref(),
            plan_file.as_deref(),
            self.tools.as_ref(),
            Some(&source),
            provenance,
            route,
        );
        let decision = tokio::select! {
            d = decision_fut => d,
            _ = cancel.cancelled() => {
                self.approval_runtime.cancel_by_source(&source, crate::domain::services::approval_runtime::CancelReason::SourceAborted).await;
                return self.terminal(&conversation_id, ToolCall::Cancelled {
                    id, request: req,
                    reason: "cancelled-during-policy".into(),
                });
            }
        };
        use permission_chain::PermissionDecision::*;
        let permission_resolution = match decision {
            Deny(reason) => {
                return self.terminal(
                    &conversation_id,
                    ToolCall::Error {
                        id,
                        request: req,
                        error: reason,
                    },
                );
            }
            Allow => Some(crate::domain::models::PermissionResolution::Policy),
            Prompt {
                server_id,
                path_hint,
            } => {
                let risk = crate::domain::models::risk_for_builtin(&req.tool_name);

                let (approval_id, rx) = self
                    .approval_runtime
                    .request_barred(
                        source.clone(),
                        req.tool_name.clone(),
                        req.input.clone(),
                        risk,
                        server_id.as_deref(),
                        path_hint.as_deref(),
                        call_tainted(
                            &source,
                            provenance,
                            task_context.operators_own_wake,
                            task_context.taint_apart_from_route,
                            hooks.as_ref().is_some_and(|h| h.tainted()),
                        ),
                        unattended,
                    )
                    .await;

                if let Some(ref real_id) = approval_id {
                    let call = ToolCall::AwaitingApproval {
                        id: id.clone(),
                        request: req.clone(),
                        approval_id: real_id.clone(),
                    };
                    self.emit(&conversation_id, &call);
                }

                let resolved = tokio::select! {
                    o = rx => match o {
                        Ok(o) => o,
                        Err(_) => {
                            return self.terminal(&conversation_id, ToolCall::Cancelled {
                                id, request: req, reason: "approval-channel-closed".into()
                            });
                        }
                    },
                    _ = cancel.cancelled() => {
                        self.approval_runtime.cancel_by_source(&source, crate::domain::services::approval_runtime::CancelReason::SourceAborted).await;
                        return self.terminal(&conversation_id, ToolCall::Cancelled {
                            id, request: req, reason: "cancelled-during-approval".into()
                        });
                    }
                };

                if let Some(real_id) = &approval_id {
                    decided_lease = self.approval_runtime.take_decision_lease(real_id).await;
                }

                #[cfg(any(test, feature = "test-instrumentation"))]
                match self.approval_resume_change.write().await.take() {
                    Some(ApprovalResumeChange::Tool(tool)) => req.tool_name = tool,
                    Some(ApprovalResumeChange::Input(input)) => req.input = input,
                    Some(ApprovalResumeChange::Source(changed)) => source = changed,
                    None => {}
                }

                // Story 14.6 AC3: re-match fingerprint before executing.
                // Guard the confluence (run_one), not the tributaries (Winston).
                // Mismatch = hard reject, never a silent re-approve.
                {
                    use crate::domain::models::invocation_fingerprint::InvocationFingerprint;
                    let scope = source.scope_agent_id();
                    match InvocationFingerprint::of(&req.tool_name, &req.input, &scope) {
                        Ok(local_fp) if local_fp == resolved.fp => { /* match — proceed */ }
                        Ok(_) => {
                            return self.terminal(
                                &conversation_id,
                                ToolCall::Error {
                                    id,
                                    request: req,
                                    error: "fingerprint mismatch: approval does not match current invocation".into(),
                                },
                            );
                        }
                        Err(_) => {
                            return self.terminal(
                                &conversation_id,
                                ToolCall::Error {
                                    id,
                                    request: req,
                                    error:
                                        "input contains non-finite float; cannot verify fingerprint"
                                            .into(),
                                },
                            );
                        }
                    }
                }

                // The task's work record learns who decided what (Story 24.3): tool, risk,
                // outcome class and resolver, never the input.
                if let Some(events) = crate::domain::ports::work_events() {
                    events.decision(
                        &req.tool_name,
                        risk,
                        &resolved.outcome,
                        resolved.resolution,
                        resolved.channel.as_ref(),
                    );
                }
                match resolved.outcome {
                    crate::domain::models::ApprovalOutcome::Once
                    | crate::domain::models::ApprovalOutcome::AlwaysTool { .. }
                    | crate::domain::models::ApprovalOutcome::AlwaysServer { .. }
                    | crate::domain::models::ApprovalOutcome::AlwaysAndSave { .. } => { /* proceed */
                    }
                    crate::domain::models::ApprovalOutcome::Reject { feedback } => {
                        let error = match feedback {
                            Some(text) => permission_chain::format_feedback_message(&text),
                            None => "Permission denied by user".to_string(),
                        };
                        return self.terminal(
                            &conversation_id,
                            ToolCall::Error {
                                id,
                                request: req,
                                error,
                            },
                        );
                    }
                    crate::domain::models::ApprovalOutcome::Cancel => {
                        return self.terminal(
                            &conversation_id,
                            ToolCall::Cancelled {
                                id,
                                request: req,
                                reason: "user-cancel".into(),
                            },
                        );
                    }
                }
                Some(resolved.resolution)
            }
        };

        // Story 23.2b: the operator's before-tool check, after policy and approval (neither
        // authorizes the other). It guards one approved call: a check that does not pass ends
        // the call with one terminal error — no `Executing`, no invocation, no after-tool check.
        // The admission facts are re-read after every wait the check itself introduces, so a mode,
        // taint or restriction change that arrived meanwhile wins over an earlier decision.
        let tool_hooks = hooks;
        let hook_admission: Arc<dyn Fn() -> HookAdmission + Send + Sync> = {
            let security = Arc::clone(&self.security);
            let restricted = skill_restriction.is_some() || agent_restriction.is_some();
            let batch_tainted = provenance == crate::domain::models::ProvenanceTag::SelfOriginated;
            // Taint that arrived after the batch's provenance was fixed (an earlier call of the
            // same batch returned peer content) is read live, at every admission.
            let turn_hooks = tool_hooks.clone();
            Arc::new(move || {
                let tainted = batch_tainted || turn_hooks.as_ref().is_some_and(|h| h.tainted());
                HookAdmission::evaluate(security.current_mode(), route, tainted, restricted)
            })
        };
        if let Some(turn_hooks) = tool_hooks
            .as_ref()
            .filter(|hooks| hooks.is_registered(HookPhase::BeforeTool))
        {
            let mut pre_passed = false;
            loop {
                match (hook_admission(), pre_passed) {
                    (HookAdmission::Eligible, false) => {
                        let outcome = turn_hooks
                            .run(HookRequest {
                                phase: HookPhase::BeforeTool,
                                cancel: cancel.clone(),
                                deadline: bound.and_then(|bound| bound.deadline),
                                admission: Arc::clone(&hook_admission),
                                call_id: Some(req.id.clone()),
                            })
                            .await;
                        match outcome {
                            HookOutcome::Passed => pre_passed = true,
                            HookOutcome::NotConfigured => break,
                            // Eligible when read here, not applicable at the spawn instant:
                            // the authority changed while the check was prepared, so the
                            // approved call is not dispatched on the older decision.
                            HookOutcome::NotApplicable(_) => {
                                return self.terminal(
                                    &conversation_id,
                                    ToolCall::Error {
                                        id,
                                        request: req,
                                        error:
                                            "The turn's authority changed while the before-tool \
                                                check was prepared, so the call was not run"
                                                .into(),
                                    },
                                );
                            }
                            HookOutcome::Cancelled => {
                                return self.terminal(
                                    &conversation_id,
                                    ToolCall::Cancelled {
                                        id,
                                        request: req,
                                        reason: "cancelled-during-before-tool-check".into(),
                                    },
                                );
                            }
                            blocked => {
                                return self.terminal(
                                    &conversation_id,
                                    ToolCall::Error {
                                        id,
                                        request: req,
                                        error: format!(
                                            "Blocked by the operator's before-tool check: {}",
                                            blocked.reason()
                                        ),
                                    },
                                );
                            }
                        }
                    }
                    (HookAdmission::Eligible, true) | (HookAdmission::Ineligible(_), false) => {
                        break;
                    }
                    (HookAdmission::Ineligible(_), true) => {
                        return self.terminal(
                            &conversation_id,
                            ToolCall::Error {
                                id,
                                request: req,
                                error: "The turn's authority changed while the before-tool check \
                                        ran, so the call was not run"
                                    .into(),
                            },
                        );
                    }
                }
            }
        }

        // Phase 4: Executing
        let started_ms = chrono::Utc::now().timestamp_millis();
        let call = ToolCall::Executing {
            id: id.clone(),
            request: req.clone(),
            started_at: now_secs,
        };
        self.emit(&conversation_id, &call);

        let invocation = crate::domain::models::ToolInvocation {
            conversation_id: &conversation_id,
            route,
            permission_resolution,
            // The same values the permission chain just judged this call
            // against — they travel with the call, never through shared state.
            agent_restriction: agent_restriction.as_ref(),
            skill_restriction: skill_restriction.as_ref(),
            parent_ctx_tokens: task_context.parent_ctx_tokens,
            parent_trace: task_context.parent_trace.as_ref(),
            parent_effort: task_context.parent_effort,
            background: task_context.background.as_ref(),
            plan_file: task_context.plan_file.as_deref(),
        };
        let progress_tx = tokio::select! {
            tx = self.progress_tx.read() => tx.clone(),
            _ = cancel.cancelled() => {
                return self.terminal(&conversation_id, ToolCall::Cancelled {
                    id, request: req, reason: "cancelled-before-execute".into(),
                });
            }
        };
        let input = req.input.clone();
        // Policy, approval and progress setup may all have awaited since the
        // batch was admitted. Check again at the actual side-effect boundary.
        let is_bash = matches!(req.tool_name.as_str(), "Bash" | "bash");
        if bound.is_some_and(|bound| bound.blocked(&cancel)) || (is_bash && cancel.is_cancelled()) {
            return self.terminal(
                &conversation_id,
                ToolCall::Cancelled {
                    id,
                    request: req,
                    reason: "cancelled-before-execute".into(),
                },
            );
        }
        let _bash_guard = if is_bash {
            bound.map(|bound| {
                bound
                    .bash_active
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                BashExecutionGuard(bound.bash_active)
            })
        } else {
            None
        };
        let execute = self.tools.execute_invocation(
            &req.tool_name,
            &req.id,
            input,
            cancel.clone(),
            progress_tx,
            &invocation,
        );
        let execute = crate::domain::ports::CALL_CONTEXT.scope(
            crate::domain::ports::CallContext {
                lease: decided_lease,
                tainted: call_taint,
            },
            execute,
        );
        let exec = if is_bash {
            // Bash owns a direct child and must observe cancellation itself:
            // dropping its future here would skip its kill-and-wait path.
            execute.await
        } else {
            tokio::select! {
                r = execute => r,
                _ = cancel.cancelled() => {
                    return self.terminal(&conversation_id, ToolCall::Cancelled {
                        id, request: req, reason: "cancelled-during-execute".into()
                    });
                }
            }
        };
        // A command whose process group could not be proved empty keeps that verdict: it is
        // never downgraded to an ordinary cancellation.
        let unproved = matches!(
            &exec,
            Err(crate::domain::errors::ToolError::ExecutionFailed(message))
                if message.contains(crate::domain::ports::CONTAINMENT_UNPROVED)
        );
        if is_bash && cancel.is_cancelled() && !unproved {
            return self.terminal(
                &conversation_id,
                ToolCall::Cancelled {
                    id,
                    request: req,
                    reason: "cancelled-during-execute".into(),
                },
            );
        }
        let duration_ms = (chrono::Utc::now().timestamp_millis() - started_ms).max(0) as u64;
        #[cfg(any(test, feature = "test-instrumentation"))]
        self.trace_step(
            "executed",
            &req.id,
            match &exec {
                Ok(out) if out.is_error => "result-flagged-error",
                Ok(_) => "result-ok",
                Err(_) => "invocation-error",
            },
        );

        // Peer content this call returned is in the turn's context from now on: this call's own
        // after-check and every later admission of the turn see it. Judged on the result the tool
        // produced, never on its projection: a peer result the store later refuses to publish
        // still entered the turn, so no check may run on that authority.
        if let (Some(turn_hooks), Ok(out)) = (tool_hooks.as_ref(), &exec)
            && (crate::domain::models::tool_output::result_taints_context(
                &req.tool_name,
                &req.input,
                out.is_error,
            )
                // Stored output may carry its producer's peer taint, resolved only after the batch:
                // until then fail closed, so neither this call's after-check nor a later check of the
                // batch runs on stale authority.
                || (req.tool_name == crate::domain::models::tool_output::READ_TOOL_NAME
                    && !out.is_error))
        {
            turn_hooks.note_taint();
        }
        // Story 23.2b: the operator's after-tool check reports on a real, settled invocation
        // (a tool-reported error included), once, on the result as the tool produced it. A failure
        // is reported beside the result and never alters it, its error, its attachments or its
        // effects. Story 23.3r: it settles before the result is projected, so no reference exists
        // while a check runs, and the check never sees (or can change) the stored body.
        if let Some(turn_hooks) = tool_hooks
            .as_ref()
            .filter(|hooks| hooks.is_registered(HookPhase::AfterTool))
            && !cancel.is_cancelled()
            && !matches!(exec, Err(crate::domain::errors::ToolError::Cancelled))
        {
            let outcome = turn_hooks
                .run(HookRequest {
                    phase: HookPhase::AfterTool,
                    cancel: cancel.clone(),
                    deadline: bound.and_then(|bound| bound.deadline),
                    admission: Arc::clone(&hook_admission),
                    call_id: Some(req.id.clone()),
                })
                .await;
            if !matches!(
                outcome,
                HookOutcome::Passed | HookOutcome::NotConfigured | HookOutcome::NotApplicable(_)
            ) {
                turn_hooks.notes.lock().unwrap().push(format!(
                    "{}the after-tool check for {} did not pass: {}",
                    crate::domain::models::hooks::NOTICE_PREFIX,
                    req.tool_name,
                    outcome.reason()
                ));
            }
        }
        #[cfg(any(test, feature = "test-instrumentation"))]
        self.trace_step("settled", &req.id, "");

        // The only door to every observer: an oversized result is committed to the session's
        // store here, after the after-tool check settled and before the terminal transition is
        // emitted (Epic 23 R5). A call whose turn was cancelled in the meantime commits nothing;
        // a command whose process group could not be proved empty keeps that verdict.
        let exec = if self
            .publish_results
            .load(std::sync::atomic::Ordering::Relaxed)
            && !(unproved && cancel.is_cancelled())
        {
            self.tools
                .publish_result(&req, &invocation, provenance, &cancel, exec)
                .await
        } else {
            exec
        };
        // Cancellation during the commit retires the provisional issuance (the service has
        // already withdrawn it) and ends the call as cancelled, with no reference.
        if cancel.is_cancelled() && matches!(exec, Err(crate::domain::errors::ToolError::Cancelled))
        {
            return self.terminal(
                &conversation_id,
                ToolCall::Cancelled {
                    id,
                    request: req,
                    reason: "cancelled-during-publication".into(),
                },
            );
        }

        // Phase 5: Terminal
        match exec {
            Ok(out) => self.terminal(
                &conversation_id,
                ToolCall::Success {
                    id,
                    request: req,
                    result: ToolCallResult {
                        output: out.content,
                        is_error: out.is_error,
                        duration_ms,
                        images: out.images,
                    },
                },
            ),
            Err(e) => self.terminal(
                &conversation_id,
                ToolCall::Error {
                    id,
                    request: req,
                    error: e.to_string(),
                },
            ),
        }
    }

    fn emit(&self, conversation_id: &str, call: &ToolCall) {
        let _ = self.events.send(ToolCallTransition {
            conversation_id: conversation_id.to_string(),
            call: call.clone(),
        });
    }

    fn terminal(&self, conversation_id: &str, call: ToolCall) -> ToolCall {
        self.emit(conversation_id, &call);
        call
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::errors::ToolError;
    use crate::domain::models::{ToolDefinition, ToolResult};
    use async_trait::async_trait;
    use std::time::Duration;

    /// An approval store that remembers nothing.
    #[derive(Debug, Default)]
    struct NoOpApprovalPersistence;

    #[async_trait]
    impl crate::domain::ports::ApprovalPersistencePort for NoOpApprovalPersistence {
        async fn load(
            &self,
        ) -> Result<
            crate::domain::services::approval_runtime::SessionApprovalSet,
            crate::domain::errors::ApprovalPersistenceError,
        > {
            Ok(Default::default())
        }

        async fn save(
            &self,
            _scope: crate::domain::models::ApprovalScope,
        ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
            Ok(())
        }
    }

    struct MockSecurity {
        mode: crate::domain::models::PermissionMode,
    }

    #[async_trait]
    impl SecurityPort for MockSecurity {
        fn current_mode(&self) -> crate::domain::models::PermissionMode {
            self.mode
        }

        fn check_blocklist(
            &self,
            _command: &str,
        ) -> Result<(), crate::domain::errors::PermissionError> {
            Ok(())
        }

        fn check_workspace_access(
            &self,
            _path: &std::path::Path,
            _op: crate::domain::models::FileOperation,
        ) -> Result<crate::domain::models::PathAccessType, crate::domain::errors::PermissionError>
        {
            Ok(crate::domain::models::PathAccessType::Workspace)
        }

        fn set_mode(&self, _mode: crate::domain::models::PermissionMode) {}
    }

    struct MockToolSet {
        parallel_safe: bool,
        delay_ms: u64,
    }

    #[async_trait]
    impl ToolSetPort for MockToolSet {
        fn available_tools(&self) -> Vec<ToolDefinition> {
            ["Mock", "Bash", "Read"]
                .into_iter()
                .map(|name| ToolDefinition {
                    name: name.to_string(),
                    description: "mock".to_string(),
                    input_schema: serde_json::json!({}),
                    parallel_safe: self.parallel_safe,
                })
                .collect()
        }

        async fn execute(
            &self,
            _tool_name: &str,
            _input: serde_json::Value,
            _cancel: CancellationToken,
        ) -> Result<ToolResult, ToolError> {
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            Ok(ToolResult {
                tool_use_id: String::new(),
                content: "ok".to_string(),
                is_error: false,
                images: vec![],
            })
        }
    }

    fn make_scheduler(
        mode: crate::domain::models::PermissionMode,
        parallel_safe: bool,
        delay_ms: u64,
    ) -> Arc<ToolScheduler> {
        let security: Arc<dyn SecurityPort> = Arc::new(MockSecurity { mode });
        let tools: Arc<dyn ToolSetPort> = Arc::new(MockToolSet {
            parallel_safe,
            delay_ms,
        });
        let approval_runtime = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        ToolScheduler::new(security, tools, approval_runtime, 16)
    }

    #[tokio::test]
    async fn scheduler_cascade_records_each_resolution_by_request() {
        use crate::domain::models::{
            ApprovalOutcome, PermissionMode, PermissionResolution, ToolInvocation,
        };
        use crate::domain::services::approval_runtime::ApprovalRuntimeEvent;
        struct Capture(
            std::sync::Mutex<std::collections::HashMap<String, Option<PermissionResolution>>>,
        );
        #[async_trait]
        impl ToolSetPort for Capture {
            fn available_tools(&self) -> Vec<ToolDefinition> {
                MockToolSet {
                    parallel_safe: false,
                    delay_ms: 0,
                }
                .available_tools()
            }
            async fn execute(
                &self,
                _: &str,
                _: serde_json::Value,
                _: CancellationToken,
            ) -> Result<ToolResult, ToolError> {
                Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: "ok".into(),
                    is_error: false,
                    images: vec![],
                })
            }
            async fn execute_invocation(
                &self,
                name: &str,
                id: &str,
                input: serde_json::Value,
                cancel: CancellationToken,
                _: Option<tokio::sync::mpsc::UnboundedSender<ToolProgressEvent>>,
                invocation: &ToolInvocation<'_>,
            ) -> Result<ToolResult, ToolError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(id.to_owned(), invocation.permission_resolution);
                self.execute(name, input, cancel).await
            }
        }
        let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        let mut events = approval.subscribe();
        let tools = Arc::new(Capture(std::sync::Mutex::new(
            std::collections::HashMap::new(),
        )));
        let scheduler = ToolScheduler::new(
            Arc::new(MockSecurity {
                mode: PermissionMode::Normal,
            }),
            tools.clone(),
            approval.clone(),
            16,
        );
        let mut handles = Vec::new();
        let mut pending = Vec::new();
        for identity in ["answered", "cascade"] {
            let scheduler = scheduler.clone();
            handles.push(tokio::spawn(async move {
                scheduler
                    .schedule(
                        ApprovalSource::ForegroundTurn {
                            conversation_id: identity.into(),
                        },
                        vec![ToolCallRequest {
                            id: identity.into(),
                            tool_name: "Bash".into(),
                            input: serde_json::json!({"command":identity}),
                        }],
                        CancellationToken::new(),
                        None,
                    )
                    .await
            }));
            let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event {
                ApprovalRuntimeEvent::Requested { id, source, .. } => {
                    assert_eq!(
                        source,
                        ApprovalSource::ForegroundTurn {
                            conversation_id: identity.into()
                        }
                    );
                    pending.push(id);
                }
                other => panic!("expected pending request, got {other:?}"),
            }
        }
        approval
            .resolve(
                &pending[0],
                ApprovalOutcome::AlwaysTool {
                    tool_name: "Bash".into(),
                },
                PermissionResolution::Operator,
            )
            .await;
        for handle in handles {
            assert!(matches!(
                handle.await.unwrap().as_slice(),
                [ToolCall::Success { .. }]
            ));
        }
        let captures = tools.0.lock().unwrap();
        assert_eq!(
            captures.get("answered"),
            Some(&Some(PermissionResolution::Operator)),
            "answered request must execute with Operator"
        );
        assert_eq!(
            captures.get("cascade"),
            Some(&Some(PermissionResolution::Policy)),
            "cascade-released request must execute with Policy"
        );
    }

    /// Story 24.3 AC7: every resolved tool approval is reported to the current task's record
    /// with its tool, risk, outcome and resolver; a channel decision carries the sender as a
    /// digest and length only; a call a session grant released is a policy decision.
    #[tokio::test]
    async fn story24_3_each_resolved_approval_is_reported_to_the_task_record() {
        use crate::domain::models::work_record::{ChannelName, ChannelRef, sender_ref};
        use crate::domain::models::{
            ApprovalOutcome, PermissionMode, PermissionResolution, ToolRisk,
        };
        use crate::domain::ports::WorkEvents;
        use crate::domain::services::approval_runtime::ApprovalRuntimeEvent;
        type Decision = (
            String,
            ToolRisk,
            bool,
            PermissionResolution,
            Option<ChannelRef>,
        );
        #[derive(Debug, Default)]
        struct Seen(std::sync::Mutex<Vec<Decision>>);
        impl WorkEvents for Seen {
            fn hook(&self, _: HookPhase, _: &HookOutcome, _: Option<&str>) {}
            fn decision(
                &self,
                tool: &str,
                risk: ToolRisk,
                outcome: &ApprovalOutcome,
                resolution: PermissionResolution,
                channel: Option<&ChannelRef>,
            ) {
                self.0.lock().unwrap().push((
                    tool.to_owned(),
                    risk,
                    matches!(outcome, ApprovalOutcome::Reject { .. }),
                    resolution,
                    channel.cloned(),
                ));
            }
            fn child(&self, _: crate::domain::ports::ChildSettlement) {}
            fn limit(&self, _: bool) {}
        }
        let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        let mut requests = approval.subscribe();
        let scheduler = ToolScheduler::new(
            Arc::new(MockSecurity {
                mode: PermissionMode::Normal,
            }),
            Arc::new(MockToolSet {
                parallel_safe: false,
                delay_ms: 0,
            }),
            approval.clone(),
            16,
        );
        let seen = Arc::new(Seen::default());
        let sender = "U0SECRETSENDER";
        for step in 0..4 {
            let scheduler = scheduler.clone();
            let events: Arc<dyn WorkEvents> = seen.clone();
            let call = tokio::spawn(crate::domain::ports::WORK_EVENTS.scope(events, async move {
                scheduler
                    .schedule(
                        ApprovalSource::ForegroundTurn {
                            conversation_id: "c".into(),
                        },
                        vec![ToolCallRequest {
                            id: format!("call-{step}"),
                            tool_name: "Bash".into(),
                            input: serde_json::json!({"command": format!("echo {step}")}),
                        }],
                        CancellationToken::new(),
                        None,
                    )
                    .await
            }));
            if step < 3 {
                let id = loop {
                    if let ApprovalRuntimeEvent::Requested { id, .. } =
                        tokio::time::timeout(Duration::from_secs(3), requests.recv())
                            .await
                            .unwrap()
                            .unwrap()
                    {
                        break id;
                    }
                };
                match step {
                    0 => {
                        approval
                            .resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
                            .await;
                    }
                    1 => {
                        approval
                            .resolve_from_channel(
                                &id,
                                ApprovalOutcome::Reject { feedback: None },
                                sender_ref(ChannelName::Slack, sender),
                            )
                            .await;
                    }
                    _ => {
                        approval
                            .resolve(
                                &id,
                                ApprovalOutcome::AlwaysTool {
                                    tool_name: "Bash".into(),
                                },
                                PermissionResolution::Operator,
                            )
                            .await;
                    }
                }
            }
            call.await.unwrap();
        }
        let seen = seen.0.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let risk = ToolRisk::Elevated;
        assert_eq!(
            seen[0],
            (
                "Bash".into(),
                risk,
                false,
                PermissionResolution::Operator,
                None
            )
        );
        assert!(seen[1].2, "the channel user rejected");
        assert_eq!(seen[1].3, PermissionResolution::Channel);
        let channel = seen[1]
            .4
            .as_ref()
            .expect("a channel decision names its sender");
        assert_eq!(
            (channel.kind, channel.sender_len),
            (ChannelName::Slack, sender.len() as u8)
        );
        assert!(
            !format!("{channel:?}").contains(sender),
            "the raw sender id is never carried"
        );
        assert_eq!(seen[2].3, PermissionResolution::Operator);
        assert_eq!(
            (seen[3].3, seen[3].4.as_ref()),
            (PermissionResolution::Policy, None),
            "released by the session grant: a policy decision"
        );
    }

    /// Story Q-6 AC3: each batch stamps ITS OWN trusted task context on its calls'
    /// `ToolInvocation`; overlapping batches sharing one scheduler and one tool
    /// adapter never see each other's, and a batch without one gets none.
    #[tokio::test]
    async fn each_batch_stamps_its_own_task_context_on_its_calls() {
        struct ContextCapture(std::sync::Mutex<Vec<(String, u32, Option<String>)>>);
        #[async_trait]
        impl ToolSetPort for ContextCapture {
            fn available_tools(&self) -> Vec<ToolDefinition> {
                MockToolSet {
                    parallel_safe: false,
                    delay_ms: 0,
                }
                .available_tools()
            }
            async fn execute(
                &self,
                _: &str,
                _: serde_json::Value,
                _: CancellationToken,
            ) -> Result<ToolResult, ToolError> {
                unreachable!("every call is dispatched with its invocation")
            }
            async fn execute_invocation(
                &self,
                _: &str,
                tool_use_id: &str,
                _: serde_json::Value,
                _: CancellationToken,
                _: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
                invocation: &crate::domain::models::ToolInvocation<'_>,
            ) -> Result<ToolResult, ToolError> {
                self.0.lock().unwrap().push((
                    tool_use_id.to_string(),
                    invocation.parent_ctx_tokens,
                    invocation.parent_trace.map(|trace| trace.trace_id.clone()),
                ));
                Ok(ToolResult {
                    tool_use_id: tool_use_id.to_string(),
                    content: "ok".into(),
                    is_error: false,
                    images: vec![],
                })
            }
        }
        let tools = Arc::new(ContextCapture(std::sync::Mutex::new(Vec::new())));
        let scheduler = ToolScheduler::new(
            Arc::new(MockSecurity {
                mode: crate::domain::models::PermissionMode::Yolo,
            }),
            tools.clone(),
            ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence)),
            16,
        );
        let batch = |id: &str| {
            vec![ToolCallRequest {
                id: id.into(),
                tool_name: "Mock".into(),
                input: serde_json::json!({}),
            }]
        };
        let source = |conversation: &str| ApprovalSource::ForegroundTurn {
            conversation_id: conversation.into(),
        };
        let context = |tokens: u32, fill: char| crate::domain::models::TaskCallContext {
            parent_ctx_tokens: tokens,
            parent_trace: Some(
                crate::domain::models::TraceContext::new(
                    fill.to_string().repeat(32),
                    fill.to_string().repeat(16),
                    1,
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        let run = |id: &'static str, conversation: &'static str, ctx| {
            let scheduler = scheduler.clone();
            let (batch, source) = (batch(id), source(conversation));
            async move {
                scheduler
                    .schedule_with_provenance_and_restriction_until(
                        source,
                        batch,
                        CancellationToken::new(),
                        None,
                        None,
                        crate::domain::models::ProvenanceTag::UserOriginated,
                        None,
                        None,
                        ctx,
                        None,
                    )
                    .await
            }
        };
        let (a, b, bare) = tokio::join!(
            run("call-a", "conv-a", context(111, 'a')),
            run("call-b", "conv-b", context(222, 'b')),
            run(
                "call-bare",
                "conv-c",
                crate::domain::models::TaskCallContext::default()
            ),
        );
        assert!(
            [a, b, bare]
                .iter()
                .flatten()
                .all(|call| matches!(call, ToolCall::Success { .. }))
        );

        let mut seen = tools.0.lock().unwrap().clone();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("call-a".into(), 111, Some("a".repeat(32))),
                ("call-b".into(), 222, Some("b".repeat(32))),
                ("call-bare".into(), 0, None),
            ]
        );
    }

    #[tokio::test]
    async fn run_one_happy_path_yolo() {
        let sched = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 0);
        let req = ToolCallRequest {
            id: "t1".into(),
            tool_name: "Mock".into(),
            input: serde_json::json!({}),
        };
        let mut rx = sched.subscribe();
        let result = sched
            .clone()
            .run_one(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                req,
                CancellationToken::new(),
                None,
                None,
                crate::domain::models::ProvenanceTag::UserOriginated,
                None,
                None,
                crate::domain::models::TaskCallContext::default(),
                None,
            )
            .await;
        assert!(result.is_terminal());
        assert!(matches!(result, ToolCall::Success { .. }));

        // Collect broadcast transitions
        let mut transitions = vec![];
        while let Ok(t) = rx.try_recv() {
            transitions.push(t.call);
        }
        assert!(
            matches!(
                &transitions[..],
                [
                    ToolCall::Validating { .. },
                    ToolCall::Scheduled { .. },
                    ToolCall::Executing { .. },
                    ToolCall::Success { .. }
                ]
            ),
            "unexpected transitions: {:?}",
            transitions
        );
    }

    #[tokio::test]
    async fn run_one_cancel_pre_schedule() {
        let sched = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 0);
        let req = ToolCallRequest {
            id: "t1".into(),
            tool_name: "Mock".into(),
            input: serde_json::json!({}),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = sched
            .clone()
            .run_one(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                req,
                cancel,
                None,
                None,
                crate::domain::models::ProvenanceTag::UserOriginated,
                None,
                None,
                crate::domain::models::TaskCallContext::default(),
                None,
            )
            .await;
        assert!(matches!(result, ToolCall::Cancelled { reason, .. } if reason == "pre-schedule"));
    }

    #[tokio::test]
    async fn run_one_cancel_during_execute() {
        let sched = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 500);
        let req = ToolCallRequest {
            id: "t1".into(),
            tool_name: "Mock".into(),
            input: serde_json::json!({}),
        };
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let sched2 = sched.clone();
        let handle = tokio::spawn(async move {
            sched2
                .run_one(
                    ApprovalSource::ForegroundTurn {
                        conversation_id: "c1".into(),
                    },
                    req,
                    cancel2,
                    None,
                    None,
                    crate::domain::models::ProvenanceTag::UserOriginated,
                    None,
                    None,
                    crate::domain::models::TaskCallContext::default(),
                    None,
                )
                .await
        });
        // Give it time to reach Executing
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        let result = handle.await.unwrap();
        assert!(
            matches!(result, ToolCall::Cancelled { reason, .. } if reason == "cancelled-during-execute")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_effect_rechecks_deadline_after_scheduler_wait() {
        static BASH_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sched = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 0);
        let mut transitions = sched.subscribe();
        // Releasing this gate is what makes the tool eligible to begin.
        let progress_gate = sched.progress_tx.write().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let task = tokio::spawn(sched.clone().run_one(
            ApprovalSource::ForegroundTurn {
                conversation_id: "c1".into(),
            },
            ToolCallRequest {
                id: "t1".into(),
                tool_name: "Mock".into(),
                input: serde_json::json!({}),
            },
            CancellationToken::new(),
            None,
            None,
            crate::domain::models::ProvenanceTag::UserOriginated,
            None,
            Some(ToolExecutionBound {
                deadline: Some(deadline),
                bash_active: &BASH_ACTIVE,
            }),
            crate::domain::models::TaskCallContext::default(),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                transitions.recv().await.unwrap().call,
                ToolCall::Executing { .. }
            ) {}
        })
        .await
        .expect("scheduler reached the progress gate");
        tokio::time::advance(Duration::from_secs(1)).await;
        drop(progress_gate);
        assert!(matches!(
            task.await.unwrap(),
            ToolCall::Cancelled { reason, .. } if reason == "cancelled-before-execute"
        ));
    }

    #[tokio::test]
    async fn scheduler_parallel_read_timing() {
        let sched = make_scheduler(crate::domain::models::PermissionMode::Yolo, true, 50);
        let batch: Vec<ToolCallRequest> = (0..3)
            .map(|i| ToolCallRequest {
                id: format!("t{}", i),
                tool_name: "Mock".into(),
                input: serde_json::json!({}),
            })
            .collect();
        let start = std::time::Instant::now();
        let results = sched
            .schedule(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                batch,
                CancellationToken::new(),
                None,
            )
            .await;
        let elapsed = start.elapsed();
        assert_eq!(results.len(), 3);
        assert!(
            elapsed < Duration::from_millis(100),
            "parallel batch took {:?}, expected < 100 ms",
            elapsed
        );
    }

    #[tokio::test]
    async fn scheduler_mixed_batch_sequential() {
        // One tool parallel_safe=false forces sequential fallback
        let security: Arc<dyn SecurityPort> = Arc::new(MockSecurity {
            mode: crate::domain::models::PermissionMode::Yolo,
        });
        let tools: Arc<dyn ToolSetPort> = Arc::new(MockToolSet {
            parallel_safe: false,
            delay_ms: 50,
        });
        let approval_runtime = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        let sched = ToolScheduler::new(security, tools, approval_runtime, 16);
        let batch: Vec<ToolCallRequest> = (0..3)
            .map(|i| ToolCallRequest {
                id: format!("t{}", i),
                tool_name: "Mock".into(),
                input: serde_json::json!({}),
            })
            .collect();
        let start = std::time::Instant::now();
        let results = sched
            .schedule(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                batch,
                CancellationToken::new(),
                None,
            )
            .await;
        let elapsed = start.elapsed();
        assert_eq!(results.len(), 3);
        assert!(
            elapsed >= Duration::from_millis(130),
            "sequential batch took {:?}, expected >= 130 ms",
            elapsed
        );
    }
    #[tokio::test]
    async fn tainted_destructive_call_reaches_existing_approval_state() {
        let scheduler = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 0);
        let mut transitions = scheduler.subscribe();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task_scheduler = scheduler.clone();
        let task = tokio::spawn(async move {
            task_scheduler
                .schedule_with_provenance(
                    ApprovalSource::ForegroundSubagent {
                        conversation_id: "tainted-node".into(),
                        parent_tool_call_id: "parent-tool".into(),
                        subagent_type: "test".into(),
                    },
                    vec![ToolCallRequest {
                        id: "sink".into(),
                        tool_name: "Bash".into(),
                        input: serde_json::json!({"command": "echo destructive"}),
                    }],
                    task_cancel,
                    None,
                    crate::domain::models::ProvenanceTag::SelfOriginated,
                )
                .await
        });

        let awaiting = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let transition = transitions.recv().await.expect("scheduler transition");
                if matches!(transition.call, ToolCall::AwaitingApproval { .. }) {
                    break;
                }
            }
        })
        .await;
        assert!(
            awaiting.is_ok(),
            "tainted destructive call must route through ApprovalRuntime"
        );
        cancel.cancel();
        let terminal = task.await.unwrap();
        assert!(matches!(terminal.as_slice(), [ToolCall::Cancelled { .. }]));
    }

    /// The wake of the operator's own background task keeps the operator's standing grants, and
    /// every way a turn can stop being that asks again.
    #[tokio::test]
    async fn the_operators_own_wake_rides_a_standing_grant_until_something_foreign_enters() {
        use crate::domain::models::conversation_delivery::LocalPrincipal;
        use crate::domain::models::{ApprovalOutcome, PermissionResolution, TaskCallContext};
        let owned = ApprovalSource::LocalSession {
            conversation_id: "c".into(),
            principal: LocalPrincipal::parse("owned-tab1").unwrap(),
        };
        let session = ApprovalSource::LocalSession {
            conversation_id: "c".into(),
            principal: LocalPrincipal::parse("session-aa").unwrap(),
        };
        // (name, source, the turn says own wake, the hooks saw taint, runs without a card)
        let cases = [
            ("own wake", owned.clone(), true, false, true),
            (
                "something foreign entered the turn or the lineage",
                owned.clone(),
                false,
                false,
                false,
            ),
            (
                "taint arrived after the batch was fixed",
                owned.clone(),
                true,
                true,
                false,
            ),
            ("another session's wake", session, true, false, false),
        ];
        for (name, source, own_wake, hooks_tainted, runs) in cases {
            let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
            let (granted, _rx) = approval
                .request(
                    ApprovalSource::ForegroundTurn {
                        conversation_id: "c".into(),
                    },
                    "Bash".into(),
                    serde_json::json!({"command": "mine"}),
                    crate::domain::models::ToolRisk::Elevated,
                    None,
                    None,
                )
                .await;
            approval
                .resolve(
                    &granted.expect("a card"),
                    ApprovalOutcome::AlwaysTool {
                        tool_name: "Bash".into(),
                    },
                    PermissionResolution::Operator,
                )
                .await;
            let scheduler = ToolScheduler::new(
                Arc::new(MockSecurity {
                    mode: crate::domain::models::PermissionMode::Yolo,
                }),
                Arc::new(MockToolSet {
                    parallel_safe: false,
                    delay_ms: 0,
                }),
                approval,
                16,
            );
            let mut transitions = scheduler.subscribe();
            let hooks = TurnHooks::new(Scripted::new(&[]));
            if hooks_tainted {
                hooks.note_taint();
            }
            let cancel = CancellationToken::new();
            let task = tokio::spawn({
                let (scheduler, cancel, hooks) = (scheduler.clone(), cancel.clone(), hooks.clone());
                async move {
                    scheduler
                        .schedule_with_provenance_and_restriction_until(
                            source,
                            vec![ToolCallRequest {
                                id: "call".into(),
                                tool_name: "Bash".into(),
                                input: serde_json::json!({"command": "theirs"}),
                            }],
                            cancel,
                            None,
                            None,
                            crate::domain::models::ProvenanceTag::SelfOriginated,
                            None,
                            None,
                            TaskCallContext {
                                operators_own_wake: own_wake,
                                ..Default::default()
                            },
                            Some(&hooks),
                        )
                        .await
                }
            });
            let asked = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match transitions.recv().await.expect("transition").call {
                        ToolCall::AwaitingApproval { .. } => return true,
                        ToolCall::Success { .. } => return false,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{name}: neither a card nor a result"));
            assert_eq!(asked, !runs, "{name}");
            cancel.cancel();
            let _ = task.await;
        }
    }

    /// A room's call is restricted by where it came from, which is no taint: the room fallback
    /// may decide it. Text that entered the turn afterwards taints it, and then nothing may.
    #[tokio::test]
    async fn a_room_call_waits_as_ordinary_until_something_else_taints_the_turn() {
        use crate::domain::models::RoomPrincipal;
        use crate::domain::services::approval_runtime::WaitKind;
        let source = ApprovalSource::Room {
            conversation_id: "c".into(),
            principal: RoomPrincipal::new(&"a".repeat(64)).unwrap(),
        };
        // (context holds peer text from before the turn, hooks saw taint, what the wait is)
        for (apart, hooks_tainted, kind) in [
            (false, false, WaitKind::Ordinary),
            (true, false, WaitKind::Elevated),
            (false, true, WaitKind::Elevated),
        ] {
            let scheduler = make_scheduler(crate::domain::models::PermissionMode::Yolo, false, 0);
            let mut transitions = scheduler.subscribe();
            let hooks = TurnHooks::new(Scripted::new(&[]));
            if hooks_tainted {
                hooks.note_taint();
            }
            let cancel = CancellationToken::new();
            let task = tokio::spawn({
                let (scheduler, cancel, hooks, source) = (
                    scheduler.clone(),
                    cancel.clone(),
                    hooks.clone(),
                    source.clone(),
                );
                async move {
                    scheduler
                        .schedule_with_provenance_and_restriction_until(
                            source,
                            vec![ToolCallRequest {
                                id: "call".into(),
                                tool_name: "Write".into(),
                                input: serde_json::json!({"file_path": "a", "content": "b"}),
                            }],
                            cancel,
                            None,
                            None,
                            crate::domain::models::ProvenanceTag::SelfOriginated,
                            None,
                            None,
                            crate::domain::models::TaskCallContext {
                                taint_apart_from_route: apart,
                                ..Default::default()
                            },
                            Some(&hooks),
                        )
                        .await
                }
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let transition = transitions.recv().await.expect("transition");
                    if matches!(transition.call, ToolCall::AwaitingApproval { .. }) {
                        return;
                    }
                }
            })
            .await
            .expect("the call waits for a card");
            let waits = scheduler
                .approval_runtime
                .pending_room_waits("c", std::time::Instant::now())
                .await;
            assert_eq!(waits.len(), 1, "{apart} {hooks_tainted}");
            assert_eq!(waits[0].kind, kind, "apart {apart}, hooks {hooks_tainted}");
            cancel.cancel();
            let _ = task.await;
        }
    }

    /// A standing grant answers the turns the operator started and nothing unattended: a cron or
    /// channel turn, and a child where the host bars children, wait for a card, whatever was
    /// loaded or given with `a`.
    #[tokio::test]
    async fn a_standing_grant_answers_the_operators_turn_and_never_cron_channel_or_a_barred_child()
    {
        use crate::domain::models::turn::TurnRoute;
        use crate::domain::models::{ApprovalOutcome, PermissionResolution};
        let grant = || {
            let mut grants =
                crate::domain::services::approval_runtime::SessionApprovalSet::default();
            grants.always_tools.insert("Bash".into());
            grants
        };
        let operator = || ApprovalSource::ForegroundTurn {
            conversation_id: "c".into(),
        };
        let child = || ApprovalSource::ForegroundSubagent {
            conversation_id: "kid".into(),
            parent_tool_call_id: "t".into(),
            subagent_type: "general".into(),
        };
        // (name, route, source, the host keeps children from grants, runs without a card)
        let cases = [
            (
                "operator's turn",
                TurnRoute::Interactive,
                operator(),
                false,
                true,
            ),
            ("cron turn", TurnRoute::Cron, operator(), false, false),
            ("channel turn", TurnRoute::Channel, operator(), false, false),
            (
                "child of the operator",
                TurnRoute::Subagent,
                child(),
                false,
                true,
            ),
            (
                "child where the host bars children",
                TurnRoute::Subagent,
                child(),
                true,
                false,
            ),
        ];
        for (name, route, source, bars_children, runs) in cases {
            for given_by_a in [false, true] {
                // `given_by_a`: nothing is loaded; an `a` on an earlier operator card gave it.
                let approval = ApprovalRuntime::with_standing_grants(
                    16,
                    Arc::new(NoOpApprovalPersistence),
                    crate::domain::models::AutoApprovePolicy::Ask,
                    if given_by_a {
                        Default::default()
                    } else {
                        grant()
                    },
                    !bars_children,
                );
                if given_by_a {
                    let (card, _rx) = approval
                        .request(
                            ApprovalSource::ForegroundTurn {
                                conversation_id: "earlier".into(),
                            },
                            "Bash".into(),
                            serde_json::json!({"command": "first"}),
                            crate::domain::models::ToolRisk::Elevated,
                            None,
                            None,
                        )
                        .await;
                    approval
                        .resolve(
                            &card.expect("a card"),
                            ApprovalOutcome::AlwaysTool {
                                tool_name: "Bash".into(),
                            },
                            PermissionResolution::Operator,
                        )
                        .await;
                }
                let scheduler = ToolScheduler::new(
                    Arc::new(MockSecurity {
                        mode: PermissionMode::Normal,
                    }),
                    Arc::new(MockToolSet {
                        parallel_safe: false,
                        delay_ms: 0,
                    }),
                    approval,
                    16,
                );
                let mut transitions = scheduler.subscribe();
                let cancel = CancellationToken::new();
                let task = tokio::spawn({
                    let (scheduler, cancel, source) =
                        (scheduler.clone(), cancel.clone(), source.clone());
                    async move {
                        scheduler
                            .schedule_with_provenance_and_restriction_until(
                                source,
                                vec![ToolCallRequest {
                                    id: "call".into(),
                                    tool_name: "Bash".into(),
                                    input: serde_json::json!({"command": "mine"}),
                                }],
                                cancel,
                                None,
                                None,
                                crate::domain::models::ProvenanceTag::UserOriginated,
                                Some(route),
                                None,
                                Default::default(),
                                None,
                            )
                            .await
                    }
                });
                let asked = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        match transitions.recv().await.expect("transition").call {
                            ToolCall::AwaitingApproval { .. } => return true,
                            ToolCall::Success { .. } => return false,
                            _ => {}
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{name}: neither a card nor a result"));
                assert_eq!(asked, !runs, "{name} (given by a: {given_by_a})");
                cancel.cancel();
                let _ = task.await;
            }
        }
    }

    // ---- Story 23.2b: the operator's tool-call hook phases ---------------------------------

    use crate::domain::models::PermissionMode;
    use crate::domain::models::hooks::{HookEvidence, HookFailure};
    use crate::domain::ports::HookUnsettled;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A runner whose settled outcomes are scripted per phase (a port double: the real
    /// confined runner is proved against the kernel in `adapters::hooks`). Records every phase
    /// it was asked to run and may run a side effect at that moment.
    struct Scripted {
        phases: Vec<HookPhase>,
        outcomes: Mutex<HashMap<HookPhase, VecDeque<HookOutcome>>>,
        calls: Mutex<Vec<HookPhase>>,
        on_run: Box<dyn Fn(HookPhase) + Send + Sync>,
    }

    impl Scripted {
        fn new(phases: &[HookPhase]) -> Arc<Self> {
            Arc::new(Self {
                phases: phases.to_vec(),
                outcomes: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
                on_run: Box::new(|_| {}),
            })
        }

        fn with(
            phases: &[HookPhase],
            outcome: (HookPhase, HookOutcome),
            on_run: impl Fn(HookPhase) + Send + Sync + 'static,
        ) -> Arc<Self> {
            let runner = Arc::new(Self {
                phases: phases.to_vec(),
                outcomes: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
                on_run: Box::new(on_run),
            });
            runner
                .outcomes
                .lock()
                .unwrap()
                .entry(outcome.0)
                .or_default()
                .push_back(outcome.1);
            runner
        }

        fn calls(&self) -> Vec<HookPhase> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl crate::domain::ports::HookRunner for Scripted {
        fn is_registered(&self, phase: HookPhase) -> bool {
            self.phases.contains(&phase)
        }
        async fn run(&self, request: HookRequest) -> HookOutcome {
            self.calls.lock().unwrap().push(request.phase);
            // The admission facts at the spawn instant, as the real runner reads them.
            if let HookAdmission::Ineligible(why) = (request.admission)() {
                return HookOutcome::NotApplicable(why);
            }
            (self.on_run)(request.phase);
            self.outcomes
                .lock()
                .unwrap()
                .get_mut(&request.phase)
                .and_then(VecDeque::pop_front)
                .unwrap_or(HookOutcome::Passed)
        }
        async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
            Ok(())
        }
    }

    /// A security double whose mode can change while a check runs.
    struct LiveMode(Mutex<PermissionMode>);

    #[async_trait]
    impl SecurityPort for LiveMode {
        fn current_mode(&self) -> PermissionMode {
            *self.0.lock().unwrap()
        }
        fn check_blocklist(
            &self,
            _command: &str,
        ) -> Result<(), crate::domain::errors::PermissionError> {
            Ok(())
        }
        fn check_workspace_access(
            &self,
            _path: &std::path::Path,
            _op: crate::domain::models::FileOperation,
        ) -> Result<crate::domain::models::PathAccessType, crate::domain::errors::PermissionError>
        {
            Ok(crate::domain::models::PathAccessType::Workspace)
        }
        fn set_mode(&self, mode: PermissionMode) {
            *self.0.lock().unwrap() = mode;
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Behavior {
        Succeeds,
        ReportsAnError,
        Fails,
        Cancels,
    }

    /// Counts invocations and the most that ever ran at once.
    struct Probe {
        executed: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        behavior: Mutex<Behavior>,
    }

    impl Probe {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                executed: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                behavior: Mutex::new(Behavior::Succeeds),
            })
        }
    }

    #[async_trait]
    impl ToolSetPort for Probe {
        fn available_tools(&self) -> Vec<ToolDefinition> {
            MockToolSet {
                parallel_safe: true,
                delay_ms: 0,
            }
            .available_tools()
        }
        async fn execute(
            &self,
            _: &str,
            _: serde_json::Value,
            _: CancellationToken,
        ) -> Result<ToolResult, ToolError> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            let behavior = *self.behavior.lock().unwrap();
            match behavior {
                Behavior::Succeeds | Behavior::ReportsAnError => Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: if matches!(behavior, Behavior::ReportsAnError) {
                        "tool-reported".into()
                    } else {
                        "ok".into()
                    },
                    is_error: matches!(behavior, Behavior::ReportsAnError),
                    images: vec![],
                }),
                Behavior::Fails => Err(ToolError::ExecutionFailed("boom".into())),
                Behavior::Cancels => Err(ToolError::Cancelled),
            }
        }
    }

    /// A scheduler plus the one turn's hook state a test drives it with.
    struct Rig {
        scheduler: Arc<ToolScheduler>,
        hooks: Arc<TurnHooks>,
    }

    impl std::ops::Deref for Rig {
        type Target = Arc<ToolScheduler>;
        fn deref(&self) -> &Self::Target {
            &self.scheduler
        }
    }

    fn hooked(mode: PermissionMode, runner: Arc<Scripted>) -> (Rig, Arc<Probe>, Arc<LiveMode>) {
        let security = Arc::new(LiveMode(Mutex::new(mode)));
        let tools = Probe::new();
        let scheduler = ToolScheduler::new(
            security.clone(),
            tools.clone(),
            ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence)),
            16,
        );
        (
            Rig {
                scheduler,
                hooks: TurnHooks::new(runner),
            },
            tools,
            security,
        )
    }

    fn request(id: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: id.into(),
            tool_name: "Read".into(),
            input: serde_json::json!({"file_path": "/tmp/hook-probe.txt"}),
        }
    }

    async fn one(
        scheduler: &Rig,
        req: ToolCallRequest,
        provenance: crate::domain::models::ProvenanceTag,
        route: Option<crate::domain::models::turn::TurnRoute>,
        cancel: CancellationToken,
    ) -> (ToolCall, Vec<ToolCall>) {
        let mut rx = scheduler.subscribe();
        let call = scheduler
            .scheduler
            .clone()
            .run_one(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                req,
                cancel,
                None,
                None,
                provenance,
                route,
                None,
                crate::domain::models::TaskCallContext::default(),
                Some(scheduler.hooks.clone()),
            )
            .await;
        let mut transitions = Vec::new();
        while let Ok(t) = rx.try_recv() {
            transitions.push(t.call);
        }
        (call, transitions)
    }

    const LOCAL: Option<crate::domain::models::turn::TurnRoute> =
        Some(crate::domain::models::turn::TurnRoute::Interactive);

    fn user() -> crate::domain::models::ProvenanceTag {
        crate::domain::models::ProvenanceTag::UserOriginated
    }

    /// A turn whose history holds another surface's text is answered by no standing grant, and
    /// nothing else about it changes: the operator's before-tool check still runs on the call
    /// once its card is answered.
    #[tokio::test]
    async fn a_barred_turn_waits_for_a_card_and_still_runs_the_operators_hooks() {
        use crate::domain::models::{ApprovalOutcome, PermissionResolution};
        for (barred, asks) in [(true, true), (false, false)] {
            let mut grants =
                crate::domain::services::approval_runtime::SessionApprovalSet::default();
            grants.always_tools.insert("Bash".into());
            let approval = ApprovalRuntime::with_standing_grants(
                16,
                Arc::new(NoOpApprovalPersistence),
                crate::domain::models::AutoApprovePolicy::Ask,
                grants,
                true,
            );
            let tools = Probe::new();
            let scheduler = ToolScheduler::new(
                Arc::new(LiveMode(Mutex::new(PermissionMode::Normal))),
                tools.clone(),
                approval.clone(),
                16,
            );
            let runner = Scripted::new(&[HookPhase::BeforeTool]);
            let hooks = TurnHooks::new(runner.clone());
            let mut transitions = scheduler.subscribe();
            let task = tokio::spawn({
                let (scheduler, hooks) = (scheduler.clone(), hooks.clone());
                async move {
                    scheduler
                        .run_one(
                            ApprovalSource::ForegroundTurn {
                                conversation_id: "c".into(),
                            },
                            ToolCallRequest {
                                id: "call".into(),
                                tool_name: "Bash".into(),
                                input: serde_json::json!({"command": "true"}),
                            },
                            CancellationToken::new(),
                            None,
                            None,
                            user(),
                            LOCAL,
                            None,
                            crate::domain::models::TaskCallContext {
                                bar_standing_grants: barred,
                                ..Default::default()
                            },
                            Some(hooks),
                        )
                        .await
                }
            });
            let mut asked = false;
            loop {
                let transition = tokio::time::timeout(Duration::from_secs(5), transitions.recv())
                    .await
                    .expect("a transition")
                    .expect("open");
                match transition.call {
                    ToolCall::AwaitingApproval { approval_id, .. } => {
                        asked = true;
                        approval
                            .resolve(
                                &approval_id,
                                ApprovalOutcome::Once,
                                PermissionResolution::Operator,
                            )
                            .await;
                    }
                    ToolCall::Success { .. } => break,
                    _ => {}
                }
            }
            task.await.unwrap();
            assert_eq!(asked, asks, "barred: {barred}");
            assert_eq!(runner.calls(), [HookPhase::BeforeTool], "barred: {barred}");
            assert_eq!(tools.executed.load(Ordering::SeqCst), 1, "barred: {barred}");
        }
    }

    #[tokio::test]
    async fn a_before_check_that_does_not_pass_ends_the_call_with_one_terminal_and_no_effect() {
        let evidence = HookEvidence::default();
        for outcome in [
            HookOutcome::QualityFailed(evidence),
            HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded),
            HookOutcome::Refused(crate::domain::models::hooks::HookRefusal::ExecutableChanged),
        ] {
            let runner = Scripted::with(
                &[HookPhase::BeforeTool, HookPhase::AfterTool],
                (HookPhase::BeforeTool, outcome.clone()),
                |_| {},
            );
            let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner.clone());
            let (call, transitions) = one(
                &scheduler,
                request("t1"),
                user(),
                LOCAL,
                CancellationToken::new(),
            )
            .await;
            let ToolCall::Error { error, .. } = &call else {
                panic!("{outcome:?}: {call:?}");
            };
            assert!(error.contains("before-tool check"), "{error}");
            assert_eq!(
                tools.executed.load(Ordering::SeqCst),
                0,
                "{outcome:?}: no invocation"
            );
            assert_eq!(
                runner.calls(),
                [HookPhase::BeforeTool],
                "{outcome:?}: no post"
            );
            assert!(
                !transitions
                    .iter()
                    .any(|t| matches!(t, ToolCall::Executing { .. })),
                "{outcome:?}: no Executing"
            );
            assert_eq!(
                transitions.iter().filter(|t| t.is_terminal()).count(),
                1,
                "{outcome:?}: one terminal"
            );
        }
        // A cancellation during the check is one cancelled terminal, still no effect.
        let runner = Scripted::with(
            &[HookPhase::BeforeTool],
            (HookPhase::BeforeTool, HookOutcome::Cancelled),
            |_| {},
        );
        let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner);
        let (call, _) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(call, ToolCall::Cancelled { .. }), "{call:?}");
        assert_eq!(tools.executed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_passing_before_check_admits_one_invocation_and_the_after_check_runs_once() {
        for behavior in [
            Behavior::Succeeds,
            Behavior::ReportsAnError,
            Behavior::Fails,
        ] {
            let runner = Scripted::new(&[HookPhase::BeforeTool, HookPhase::AfterTool]);
            let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner.clone());
            *tools.behavior.lock().unwrap() = behavior;
            let (_, _) = one(
                &scheduler,
                request("t1"),
                user(),
                LOCAL,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(tools.executed.load(Ordering::SeqCst), 1, "{behavior:?}");
            assert_eq!(
                runner.calls(),
                [HookPhase::BeforeTool, HookPhase::AfterTool],
                "{behavior:?}: pre once, post once, in order"
            );
        }
        // A cancelled invocation is not a settled invocation: no report.
        let runner = Scripted::new(&[HookPhase::AfterTool]);
        let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner.clone());
        *tools.behavior.lock().unwrap() = Behavior::Cancels;
        let (_, _) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        assert!(runner.calls().is_empty(), "no post for a cancelled call");
    }

    #[tokio::test]
    async fn a_failing_after_check_is_reported_beside_the_result_and_never_alters_it() {
        let control = {
            let (scheduler, _, _) = hooked(PermissionMode::Yolo, Scripted::new(&[]));
            one(
                &scheduler,
                request("t1"),
                user(),
                LOCAL,
                CancellationToken::new(),
            )
            .await
            .0
        };
        let runner = Scripted::with(
            &[HookPhase::AfterTool],
            (
                HookPhase::AfterTool,
                HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit {
                    code: 7,
                    diagnostic: "post broke".into(),
                }),
            ),
            |_| {},
        );
        let (scheduler, _, _) = hooked(PermissionMode::Yolo, runner);
        let (call, _) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        let (ToolCall::Success { result: kept, .. }, ToolCall::Success { result: plain, .. }) =
            (&call, &control)
        else {
            panic!("{call:?} / {control:?}");
        };
        assert_eq!(kept.output, plain.output);
        assert_eq!(kept.is_error, plain.is_error);
        assert_eq!(kept.images, plain.images);
        let notes = scheduler.hooks.take_notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("after-tool check") && notes[0].contains("post broke"),
            "{notes:?}"
        );
        assert!(scheduler.hooks.take_notes().is_empty(), "drained once");
    }

    #[tokio::test]
    async fn contexts_that_admit_no_hook_run_the_call_exactly_as_without_one() {
        use crate::domain::models::ProvenanceTag::SelfOriginated;
        use crate::domain::models::turn::TurnRoute;
        let cases: [(
            &str,
            PermissionMode,
            crate::domain::models::ProvenanceTag,
            Option<TurnRoute>,
        ); 4] = [
            ("plan mode", PermissionMode::Plan, user(), LOCAL),
            ("peer-tainted", PermissionMode::Yolo, SelfOriginated, LOCAL),
            (
                "remote peer",
                PermissionMode::Yolo,
                user(),
                Some(TurnRoute::RemotePeer),
            ),
            (
                "delegated",
                PermissionMode::Yolo,
                user(),
                Some(TurnRoute::Subagent),
            ),
        ];
        for (name, mode, provenance, route) in cases {
            let runner = Scripted::with(
                &[HookPhase::BeforeTool, HookPhase::AfterTool],
                (
                    HookPhase::BeforeTool,
                    HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded),
                ),
                |_| {},
            );
            let (scheduler, tools, _) = hooked(mode, runner.clone());
            let (call, _) = one(
                &scheduler,
                request("t1"),
                provenance,
                route,
                CancellationToken::new(),
            )
            .await;
            assert!(matches!(call, ToolCall::Success { .. }), "{name}: {call:?}");
            assert_eq!(
                tools.executed.load(Ordering::SeqCst),
                1,
                "{name}: ordinary behaviour kept"
            );
            // Not a refusal and not a pass: the before-check is never even asked for.
            assert!(
                !runner.calls().contains(&HookPhase::BeforeTool),
                "{name}: {:?}",
                runner.calls()
            );
            assert!(scheduler.hooks.take_notes().is_empty(), "{name}");
        }
        // Control for the table: the same failing script blocks an eligible call.
        let runner = Scripted::with(
            &[HookPhase::BeforeTool],
            (
                HookPhase::BeforeTool,
                HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded),
            ),
            |_| {},
        );
        let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner);
        let (call, _) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(call, ToolCall::Error { .. }));
        assert_eq!(tools.executed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_mode_change_while_the_before_check_ran_blocks_the_dispatch() {
        let security_slot: Arc<Mutex<Option<Arc<LiveMode>>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&security_slot);
        let runner = Scripted::with(
            &[HookPhase::BeforeTool],
            (HookPhase::BeforeTool, HookOutcome::Passed),
            move |_| {
                // The operator switches to Plan while the check is running.
                if let Some(security) = slot.lock().unwrap().as_ref() {
                    security.set_mode(PermissionMode::Plan);
                }
            },
        );
        let (scheduler, tools, security) = hooked(PermissionMode::Yolo, runner);
        *security_slot.lock().unwrap() = Some(security);
        let (call, transitions) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        let ToolCall::Error { error, .. } = &call else {
            panic!("{call:?}");
        };
        assert!(error.contains("authority changed"), "{error}");
        assert_eq!(
            tools.executed.load(Ordering::SeqCst),
            0,
            "passing check, still no dispatch"
        );
        assert!(
            !transitions
                .iter()
                .any(|t| matches!(t, ToolCall::Executing { .. }))
        );
    }

    #[tokio::test]
    async fn only_a_batch_with_an_applicable_tool_hook_is_serialized() {
        async fn peak(runner: Arc<Scripted>) -> usize {
            let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner);
            let batch = (0..3).map(|i| request(&format!("t{i}"))).collect();
            let done = scheduler
                .scheduler
                .clone()
                .schedule_with_provenance_and_restriction_until(
                    ApprovalSource::ForegroundTurn {
                        conversation_id: "c1".into(),
                    },
                    batch,
                    CancellationToken::new(),
                    None,
                    None,
                    crate::domain::models::ProvenanceTag::UserOriginated,
                    LOCAL,
                    None,
                    crate::domain::models::TaskCallContext::default(),
                    Some(&scheduler.hooks),
                )
                .await;
            assert_eq!(done.len(), 3);
            tools.max_active.load(Ordering::SeqCst)
        }
        assert_eq!(
            peak(Scripted::new(&[])).await,
            3,
            "ordinary batches stay parallel"
        );
        assert_eq!(
            peak(Scripted::new(&[HookPhase::OnStop])).await,
            3,
            "a stop-only registration does not serialize tool batches"
        );
        assert_eq!(peak(Scripted::new(&[HookPhase::BeforeTool])).await, 1);
        assert_eq!(peak(Scripted::new(&[HookPhase::AfterTool])).await, 1);
    }

    #[tokio::test]
    async fn authority_lost_while_the_check_was_prepared_does_not_dispatch_the_call() {
        let runner = Scripted::with(
            &[HookPhase::BeforeTool],
            (
                HookPhase::BeforeTool,
                HookOutcome::NotApplicable(crate::domain::models::hooks::HookIneligible::PlanMode),
            ),
            |_| {},
        );
        let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner);
        let (call, _) = one(
            &scheduler,
            request("t1"),
            user(),
            LOCAL,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(call, ToolCall::Error { .. }), "{call:?}");
        assert_eq!(tools.executed.load(Ordering::SeqCst), 0);
    }

    /// Story 23.2b (2br, RR-9): peer content returned by one call of a batch is in the turn's
    /// context for every later call of that batch, whatever provenance the batch started with.
    #[tokio::test]
    async fn peer_content_returned_mid_batch_makes_later_checks_inadmissible() {
        let admitted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&admitted);
        let runner = Scripted::with(
            &[HookPhase::BeforeTool, HookPhase::AfterTool],
            (HookPhase::BeforeTool, HookOutcome::Passed),
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        );
        let (scheduler, tools, _) = hooked(PermissionMode::Yolo, runner);
        let batch = vec![
            ToolCallRequest {
                id: "peer".into(),
                tool_name: "a2a__ask".into(),
                input: serde_json::json!({}),
            },
            request("later"),
        ];
        let done = scheduler
            .scheduler
            .clone()
            .schedule_with_provenance_and_restriction_until(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                batch,
                CancellationToken::new(),
                None,
                None,
                user(),
                LOCAL,
                None,
                crate::domain::models::TaskCallContext::default(),
                Some(&scheduler.hooks),
            )
            .await;
        assert!(
            done.iter()
                .all(|call| matches!(call, ToolCall::Success { .. })),
            "{done:?}"
        );
        assert_eq!(tools.executed.load(Ordering::SeqCst), 2, "both calls run");
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            1,
            "only the first call's before-check was admitted: its own after-check and every check \
             of the later call saw the peer content"
        );
    }

    /// Story 23.2b (2br, review finding 6): stored output may carry its producer's peer taint, which
    /// is resolved only after the batch; until then reading it fails closed, so neither its own
    /// after-check nor a later check of the batch runs on stale authority.
    #[tokio::test]
    async fn reading_stored_output_makes_later_checks_of_the_batch_inadmissible() {
        let admitted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&admitted);
        let runner = Scripted::with(
            &[HookPhase::BeforeTool, HookPhase::AfterTool],
            (HookPhase::BeforeTool, HookOutcome::Passed),
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        );
        let (scheduler, _tools, _) = hooked(PermissionMode::Yolo, runner);
        let batch = vec![
            ToolCallRequest {
                id: "stored".into(),
                tool_name: crate::domain::models::tool_output::READ_TOOL_NAME.into(),
                input: serde_json::json!({}),
            },
            request("later"),
        ];
        let done = scheduler
            .scheduler
            .clone()
            .schedule_with_provenance_and_restriction_until(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c1".into(),
                },
                batch,
                CancellationToken::new(),
                None,
                None,
                user(),
                LOCAL,
                None,
                crate::domain::models::TaskCallContext::default(),
                Some(&scheduler.hooks),
            )
            .await;
        assert_eq!(done.len(), 2);
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            1,
            "only the stored-output call's own before-check was admitted"
        );
    }
}

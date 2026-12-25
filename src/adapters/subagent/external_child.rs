//! The body of a spoke whose work is done by an external ACP agent (Story 24.5).
//!
//! `InProcessSubagentRunner::launch` runs the same admission for every child (immediate-parent
//! delegation and reservation, fan-out slot, deadline, isolation, registry, status bridge,
//! settlement) and then runs this instead of the provider loop. Everything here happens after
//! the grant is reserved and before the child is reported terminal:
//!
//! 1. the child's own work record `begin` (when its dispatch task records),
//! 2. the confined process (nothing is started unless the strict sandbox profile is enforced),
//! 3. the SDK exchange, streaming the peer's text into the spoke's spool as it arrives,
//! 4. the peer's whole process group stopped and reaped within the profile's teardown bound,
//! 5. the settlement into the exact parent task and the child's own `end`, then
//! 6. the terminal status. A failed, refused, limited or interrupted turn is never `Completed`.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adapters::acp_client::broker::{AttemptIdentity, BrokerDeps, LocalBroker};
use crate::adapters::acp_client::driver::{
    AttemptEnd, AttemptInput, FailureKind, UpdateSink, run_attempt,
};
use crate::adapters::acp_client::ingress::IngressLimits;
use crate::adapters::acp_client::launch::launch;
use crate::adapters::acp_client::{Admitted, ExternalAgents};
use crate::domain::models::tool_call::ApprovalSource;
use crate::domain::models::{AgentId, CapabilityToken, ModelTier, NodeState, TokenUsage};
use crate::domain::ports::{
    AuthorityProvider, ChildSettlement, ChildTurnEnd, ChildTurnFacts, DispatchTask, SecurityPort,
};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::tool_scheduler::ToolScheduler;
use crate::infrastructure::subagent::{SpoolMeta, SubagentSpool};

/// Everything the external body needs from the launch that admitted it.
pub(super) struct ExternalChild {
    pub agents: Arc<ExternalAgents>,
    pub admitted: Admitted,
    pub ceilings: Arc<crate::adapters::acp_client::guard::TerminalCeilings>,
    pub prompt: String,
    pub tier: ModelTier,
    pub scheduler: Arc<ToolScheduler>,
    pub approval: Arc<ApprovalRuntime>,
    pub tree: Arc<crate::infrastructure::subagent::node_tree::NodeTree>,
    pub security: Arc<dyn SecurityPort>,
    pub authority: Arc<dyn AuthorityProvider>,
    pub token: CapabilityToken,
    pub agent_id: AgentId,
    pub task_id: String,
    pub subagent_type: String,
    pub started_at_ms: i64,
    /// The spoke's own checkout: served only through the broker.
    pub workspace: std::path::PathBuf,
    pub cancel: CancellationToken,
    /// What remains of the child's wall-clock allowance (admission to deadline).
    pub remaining: Option<std::time::Duration>,
    pub spool: Arc<SubagentSpool>,
    pub status_tx: mpsc::Sender<NodeState>,
    pub bridge_tx: mpsc::Sender<NodeState>,
    pub child_state: Arc<crate::adapters::subagent::ChildState>,
    pub yield_tx: mpsc::Sender<String>,
    pub dispatch: Option<Arc<dyn DispatchTask>>,
    pub limits: IngressLimits,
}

struct SpoolSink {
    spool: Arc<SubagentSpool>,
    task_id: String,
}

#[async_trait]
impl UpdateSink for SpoolSink {
    async fn text(&self, chunk: &str) {
        if let Err(error) = self.spool.append(&self.task_id, chunk.as_bytes()).await {
            tracing::warn!(task_id = %self.task_id, %error, "external agent spool append failed");
        }
    }
}

async fn publish(child: &ExternalChild, state: NodeState) {
    if let Err(e) = child.status_tx.send(state).await {
        tracing::warn!(error = %e, "status_tx send failed");
    }
    if let Err(e) = child.bridge_tx.send(state).await {
        tracing::warn!(error = %e, "bridge_tx send failed");
    }
    let _ = child.child_state.status.send_replace(state);
    let metrics = child.child_state.current_metrics();
    let meta = SpoolMeta {
        status: state,
        tokens_in: metrics.tokens_in,
        tokens_out: metrics.tokens_out,
        started_at: child.started_at_ms,
        ended_at: state
            .is_terminal()
            .then(|| chrono::Utc::now().timestamp_millis()),
        subagent_type: child.subagent_type.clone(),
        agent_id: child.agent_id.as_str().to_owned(),
    };
    if let Err(e) = child.spool.write_meta(&child.task_id, &meta).await {
        tracing::warn!(task_id = %child.task_id, error = %e, "Spool meta write failed");
    }
}

/// The content-free line shown to the operator for a non-success: which kind of failure,
/// never peer text, stderr or payload bytes.
fn reason(end: &AttemptEnd) -> &'static str {
    use agent_client_protocol::StopReason as S;
    match end {
        AttemptEnd::EndTurn => "completed",
        AttemptEnd::Stopped(S::Refusal) => "the external agent refused to continue",
        AttemptEnd::Stopped(S::MaxTokens) => "the external agent reached its token limit",
        AttemptEnd::Stopped(S::MaxTurnRequests) => {
            "the external agent reached its turn-request limit"
        }
        AttemptEnd::Stopped(S::Cancelled) => "the external agent reported cancellation",
        AttemptEnd::Stopped(_) => "the external agent stopped without finishing",
        AttemptEnd::Cancelled => "the external agent was cancelled",
        AttemptEnd::TimedOut => "the external agent exceeded its deadline",
        AttemptEnd::Failed(FailureKind::Negotiation) => {
            "the external agent does not speak ACP version 1"
        }
        AttemptEnd::Failed(FailureKind::Violation(_)) => {
            "the external agent broke the agreed message limits"
        }
        AttemptEnd::Failed(FailureKind::Protocol) => "the external agent's reply was invalid",
        AttemptEnd::Failed(FailureKind::PeerExited) => "the external agent disconnected",
        AttemptEnd::Failed(FailureKind::ContainmentUnproved) => {
            "the external agent could not be proved stopped"
        }
        AttemptEnd::Failed(FailureKind::Internal) => "the external agent could not be driven",
    }
}

pub(super) async fn run_external_child(child: ExternalChild) {
    publish(&child, NodeState::Running).await;

    // The child's own turn is recorded before anything of the peer runs.
    let turn = child.dispatch.as_ref().map(|task| {
        task.child_turn(ChildTurnFacts {
            agent_id: child.agent_id.as_str().to_owned(),
            token: child.token.clone(),
            profile: child.admitted.profile.name.clone(),
            tier: child.tier,
        })
    });

    // The peer's brokered work lands in the child's own record: its decisions and hooks are
    // written there, not to whichever task happens to be current.
    let (end, text, started) = match &turn {
        Some(turn) => {
            crate::domain::ports::WORK_EVENTS
                .scope(turn.events(), run_peer(&child, Some(turn)))
                .await
        }
        None => run_peer(&child, None).await,
    };
    if started {
        // What a started peer used is unknowable: the whole reservation is spent, never
        // refunded to the parent. Only a launch that failed before exec refunds.
        if let Err(error) = child.authority.debit_reservation(&child.token.id).await {
            tracing::warn!(%error, "an external agent's reservation could not be debited");
        }
    }

    let (state, outcome) = match end {
        AttemptEnd::EndTurn => (NodeState::Completed, ChildTurnEnd::Completed),
        AttemptEnd::Cancelled
        | AttemptEnd::Stopped(agent_client_protocol::StopReason::Cancelled) => {
            (NodeState::Cancelled, ChildTurnEnd::Cancelled)
        }
        _ => (NodeState::Failed, ChildTurnEnd::Failed),
    };
    if state != NodeState::Completed {
        let line = format!("\n[external agent] {}\n", reason(&end));
        let _ = child.spool.append(&child.task_id, line.as_bytes()).await;
    }
    // Settled into the exact parent task and the child's own `end` is durable before the
    // terminal is published, so whoever sees the terminal sees the finished records.
    if let Some(task) = &child.dispatch {
        task.events().child(ChildSettlement {
            child_id: child.agent_id.as_str().to_owned(),
            token: child.token.id,
            outcome: match outcome {
                ChildTurnEnd::Completed => {
                    crate::domain::models::work_record::ChildOutcome::Completed
                }
                ChildTurnEnd::Failed => crate::domain::models::work_record::ChildOutcome::Failed,
                ChildTurnEnd::Cancelled => {
                    crate::domain::models::work_record::ChildOutcome::Cancelled
                }
            },
            model: format!("acp:{}", child.admitted.profile.name),
            // Nothing the peer used is measured here: zero counts with `priced = false` mean
            // "not observed", and the child's own record names the gap.
            usage: TokenUsage {
                tokens_in: 0,
                tokens_out: 0,
                parent_ctx: 0,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            },
        });
    }
    if let Some(turn) = &turn {
        turn.finish(outcome).await;
    }
    // The yield (result body) first, then the terminal status.
    match state {
        NodeState::Completed | NodeState::Cancelled if !text.is_empty() => {
            use crate::infrastructure::orchestrator::{
                SPOKE_SUMMARY_MAX_BYTES, SpokeYield, spoke_summary,
            };
            let yielded = SpokeYield {
                summary: spoke_summary(&text, SPOKE_SUMMARY_MAX_BYTES).to_string(),
                detail: text,
            };
            if let Ok(json) = serde_json::to_string(&yielded) {
                let _ = child.yield_tx.send(json).await;
            }
        }
        _ => {}
    }
    publish(&child, state).await;
}

/// The sandbox facts of the peer, derived from the grants actually prepared for it: its private
/// scratch directory and the fixed device files are its writable roots, its read grants are
/// read-only roots, and there is no network.
fn confinement_facts(
    prepared: &crate::domain::models::sandbox::ExternalAgentProfile,
) -> crate::domain::models::work_record::SandboxSnapshot {
    use crate::domain::models::work_record::{PolicyClass, RootKind, SandboxSnapshot, root_for};
    let mut roots = vec![root_for(&prepared.scratch.path, RootKind::Temp)];
    roots.extend(
        crate::adapters::sandbox::landlock::HOOK_DEVICE_FILES
            .iter()
            .map(std::path::Path::new)
            .filter(|path| path.exists())
            .map(|path| root_for(path, RootKind::Device)),
    );
    SandboxSnapshot {
        policy: PolicyClass::WorkspaceWrite,
        network: false,
        backend: "landlock".to_owned(),
        enforcing: true,
        off: false,
        roots,
        read_only: prepared
            .read_paths
            .iter()
            .map(|grant| root_for(&grant.path, RootKind::Configured))
            .collect(),
    }
}

/// Start the confined peer and drive it. Never panics the caller: every failure is an end.
async fn run_peer(
    child: &ExternalChild,
    turn: Option<&Arc<dyn crate::domain::ports::ChildTurnRecord>>,
) -> (AttemptEnd, String, bool) {
    let profile = &child.admitted.profile;
    if child.cancel.is_cancelled() {
        return (AttemptEnd::Cancelled, String::new(), false);
    }
    // Nothing of the peer exists until the strict profile is enforced: a refusal here is the
    // end of the attempt, and no process was ever started.
    let window = tokio::time::Instant::now() + child.remaining.unwrap_or(profile.deadline);
    let started = match launch(
        child.admitted.sandbox.as_ref(),
        profile,
        child.agents.scratch_base(),
        #[cfg(feature = "test-acp-fixture")]
        child.agents.launch_fault(),
        #[cfg(not(feature = "test-acp-fixture"))]
        crate::adapters::acp_client::launch::LaunchFault::default(),
        || async {
            #[cfg(feature = "test-acp-fixture")]
            child.agents.run_before_spawn(child.agent_id.as_str());
            if child.cancel.is_cancelled() || tokio::time::Instant::now() >= window {
                return false;
            }
            // The delegated grant is read again now: revoked, expired or exhausted means no
            // process. (A profile with no file grants has no flag to test; it is live while
            // its token is.)
            !matches!(
                child
                    .authority
                    .validate(
                        &child.token,
                        &crate::domain::models::CapabilityFlag::ReadFs,
                        &child.agent_id,
                    )
                    .await,
                Err(error) if !matches!(error, crate::domain::ports::AuthorityError::Denied { .. })
            )
        },
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            tracing::warn!(%error, "external agent was not started");
            return (
                AttemptEnd::Failed(FailureKind::Internal),
                String::new(),
                false,
            );
        }
    };
    // The confinement is stated only now: the spawn succeeded, so the sandbox's pre-exec
    // restrictions were installed. A launch that failed or was refused earlier leaves no child
    // record claiming enforcement.
    if let Some(turn) = turn {
        turn.begin(confinement_facts(&started.confinement)).await;
    }
    child.agents.note_started();
    let deadline = child.remaining.map_or(profile.deadline, |remaining| {
        remaining.min(profile.deadline)
    });
    let broker = LocalBroker::new(BrokerDeps {
        identity: AttemptIdentity {
            agent_id: child.agent_id.clone(),
            source: ApprovalSource::ForegroundSubagent {
                conversation_id: child.agent_id.as_str().to_owned(),
                parent_tool_call_id: child.task_id.clone(),
                subagent_type: "acp".to_owned(),
            },
        },
        grants: profile.grants,
        ceilings: child.ceilings.clone(),
        workspace: child.workspace.clone(),
        scheduler: Arc::clone(&child.scheduler),
        approval: Arc::clone(&child.approval),
        tree: Arc::clone(&child.tree),
        security: Arc::clone(&child.security),
        authority: Arc::clone(&child.authority),
        token: child.token.clone(),
        terminals: child.agents.terminals(),
        cancel: child.cancel.clone(),
        approval_wait: child.agents.approval_wait(),
        deadline,
        release_bound: profile.teardown,
    });
    let sink = Arc::new(SpoolSink {
        spool: Arc::clone(&child.spool),
        task_id: child.task_id.clone(),
    });
    let report = run_attempt(
        started,
        AttemptInput {
            prompt: child.prompt.clone(),
            cwd: child.workspace.clone(),
            grants: profile.grants,
            limits: child.limits,
            deadline,
            teardown: profile.teardown,
            #[cfg(feature = "test-acp-fixture")]
            inject_stop_failure: child.agents.stop_failure(),
        },
        broker,
        sink,
        child.cancel.clone(),
    )
    .await;
    child
        .agents
        .note_attempt(crate::adapters::acp_client::AttemptRecord {
            agent_id: child.agent_id.as_str().to_owned(),
            end: report.end,
            ingress: report.ingress,
        });
    (report.end, report.text, true)
}

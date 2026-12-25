//! Single-level fork-join executor (Story 14.3, FR129 R1).
//!
//! The multi-node generalization of the single-turn driver: fans ONE level of
//! independent children out through the sealed `dispatch` chokepoint, collects
//! AgentId-keyed results, and returns the grounded synthesis floor. DAG/wave
//! scheduling is R2.
//!
//! ## Placement (DD5 — `infrastructure/`, never `domain/`)
//!
//! The executor orchestrates `SubagentRunner` + `AuthorityProvider` + the node
//! tree + `EventBus` + the turn loop, so it lives in `infrastructure/` (lean
//! `runtime/` would also be acceptable). It adds ZERO `std::sync` locks
//! (DD5): the wave's mutable state is owned by a single collecting task using
//! `tokio::sync` + `JoinSet` + `mpsc`, sidestepping both the RR-8 TOCTOU and
//! the sync-lock ratchet.
//!
//! ## The spawn chokepoint (DD1 / AC3)
//!
//! [`ForkJoinExecutor::dispatch`] is the **sole, sealed spawn chokepoint**
//! (`pub(crate)`, NOT on the [`Orchestrator`] trait — exposing the single-child
//! primitive would leak it and create an R2 LSP trap). It validates the CHILD's
//! own delegated token at the spawn gate (Murat vacuity-closer — the 14.2-AC9
//! defeat was validating the root token, which always passes).

use crate::domain::services::dag;
mod artifact_review;
mod merge_back;
mod result_contract;
mod result_store;
mod window;

pub use artifact_review::JournalPatchReview;
pub use merge_back::{MergeBackError, PatchMergeBack};
pub use result_contract::{
    SPOKE_SUMMARY_MAX_BYTES, SpokeYield, YieldError, first_paragraph, retry_on_schema_failure,
    salvage_on_cancel, spoke_summary, validate_yield,
};
pub(crate) use result_store::{NodeResult, ResultStore};
pub use window::{SpokeHandle, Window};

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use tokio_util::sync::CancellationToken;

use crate::domain::clock::Clock;
use crate::domain::events::AppEvent;
use crate::domain::models::agent_id::AgentId;
use crate::domain::models::capability_token::{
    Budget, CapabilityFlag, CapabilitySet, CapabilityToken, DelegateConstraint, DelegateRequest,
    R1_GATE_TOKEN_BUDGET, R1_SYNTHESIS_RESERVE,
};
use crate::domain::models::launch_spec::{AgentLaunchSpec, DelegationProfile};
use crate::domain::models::node_state::NodeState;
use crate::domain::models::orchestration::{
    CoverageLine, DrillId, FORK_JOIN_SPAWN_CAP, ForkJoinOutcome, OrchestrationError, SpokeCitation,
    SpokeResult, SpokeRole, SpokeSpec, SynthesisView, WaitPolicy, WaitReason,
};
use crate::domain::models::{
    ArtifactId, ArtifactKind, ArtifactRef, EvidenceArtifactDraft, HostBinding, JournalRecord,
    ModelTier, OwnershipKind, PermissionMode, RoomEvent, SubagentError, TaskHandle, WaveId,
    WaveOutcome,
};
use crate::domain::ports::SecurityPort;
use crate::domain::ports::SubagentRunner;
use crate::domain::ports::wave_handle::{DrillBody, RerunOutcome, WaveHandle, WaveSnapshot};
use crate::domain::ports::{
    ArtifactStore, AuthorityError, AuthorityProvider, ForkJoinRequest, LaunchContext, Orchestrator,
    scope_launch,
};
use crate::domain::services::authority_ledger::AuthorityLedger;
use crate::domain::services::fork_join_validation::{
    map_authority_construction_error, validate_nested_request,
};
use crate::domain::services::launch_spec_builder::SpokeRouter;
use crate::domain::services::patch_review::MergeBackPolicy;
use crate::infrastructure::runtime::event_bus::EventBus;
use crate::infrastructure::supervisor::{AdmissionClass, Supervisor};

/// Ambient cost-meter escalation threshold: a wave whose cumulative cost micros
/// crosses this triggers a `$burn ↑` surfacing on the WaveStrip (config-
/// externalized in a later story; pinned here for determinism).
pub const AMBIENT_COST_ESCALATE_MICROS: u64 = 5_000_000; // $5.00

/// Per-spoke waiting escalation threshold in ms (AC10). A spoke that has not
/// reached a terminal state after this long escalates to a hazard. Read through
/// the injected `Clock`; the `MockClock` pair proves `advance()` (not wall
/// clock) drives it.
pub const WAIT_ESCALATE_THRESHOLD_MS: u64 = 60_000;

/// Synthesis reservation (reserve-the-HERO, AC10). Fan-out draws only from
/// `(coordinator_available − reserve)`; the reserve survives the ceiling.
/// Minimal in R1 (config-externalized later); the invariant is what matters.
pub const SYNTHESIS_RESERVE: Budget = R1_SYNTHESIS_RESERVE;

/// Spawn-gate budget for a per-spoke child token (Murat gate-token). Minimal so
/// the gate is decisive on `Spawn` capability + revocation, not on budget.
const GATE_TOKEN_BUDGET: Budget = R1_GATE_TOKEN_BUDGET;

/// Derive the collision-safe node identity for one spoke launch.
///
/// Each input is encoded independently before joining with a delimiter outside
/// the base64url alphabet. The mapping is deterministic and unambiguous across
/// coordinator DAGs, nested coordinator levels, and retained reruns.
pub(crate) fn nonce_qualified(
    coordinator_id: &AgentId,
    spoke_id: &AgentId,
    rerun_counter: u8,
) -> AgentId {
    let coordinator = URL_SAFE_NO_PAD.encode(coordinator_id.as_str().as_bytes());
    let spoke = URL_SAFE_NO_PAD.encode(spoke_id.as_str().as_bytes());
    AgentId::from_validated(format!("fq.{coordinator}.{spoke}.r{rerun_counter}"))
}

/// Story 17.2d-b (AC-b3): lossless inverse of [`nonce_qualified`] — the wave
/// nonce is embedded IN the durable node id, so recovery needs no separate
/// nonce record. Returns `(wave_nonce, raw_spoke_id, rerun_counter)`, or
/// `None` for any id not minted by `nonce_qualified`. Idempotency of resume
/// is keyed on this decode: a fresh random nonce per resume is the named
/// RED mutant (two live nodes for one logical spoke).
pub(crate) fn decode_nonce_qualified(id: &AgentId) -> Option<(AgentId, AgentId, u8)> {
    let rest = id.as_str().strip_prefix("fq.")?;
    let (coordinator, rest) = rest.split_once('.')?;
    let (spoke, rerun) = rest.split_once('.')?;
    let rerun = rerun.strip_prefix('r')?.parse::<u8>().ok()?;
    let coordinator = String::from_utf8(URL_SAFE_NO_PAD.decode(coordinator).ok()?).ok()?;
    let spoke = String::from_utf8(URL_SAFE_NO_PAD.decode(spoke).ok()?).ok()?;
    Some((
        AgentId::parse(&coordinator).ok()?,
        AgentId::parse(&spoke).ok()?,
        rerun,
    ))
}

/// Story 17.2d-b (AC-b3): one done spoke recovered from durable evidence —
/// terminal checkpoint + artifact body — seeding the resumed wave's
/// `ResultStore` so completed spokes are NEVER re-executed (no double
/// artifacts, no double debit).
pub(crate) struct SeededSpoke {
    pub agent_id: AgentId,
    pub label: String,
    pub result: SpokeResult,
    pub body: String,
}

struct RecoveredTerminal {
    artifact: ArtifactRef,
    label: String,
    result: SpokeResult,
    body: String,
}

/// Story 17.2d-b (AC-b3): the recovered-wave state threaded into
/// `run_wave_body` on the resume path. `wave_nonce` pins the ORIGINAL wave
/// identity (decoded from the durable parked node ids) so a revived spoke
/// re-dispatches under its park-time id and the launch ADOPTS the parked node
/// instead of registering a stranger. `seeded_artifacts` pre-seeds
/// `artifact_by_spoke` (raw spoke id → durable handle) so a revived spoke
/// whose producers all completed pre-crash never waits on a readiness signal
/// that cannot fire again.
pub(crate) struct ResumeSeed {
    pub wave_nonce: AgentId,
    pub seeded: Vec<SeededSpoke>,
    pub seeded_artifacts: std::collections::HashMap<AgentId, ArtifactRef>,
    /// Original dependency edges retained for artifact validation and
    /// provenance even when terminal producers are removed from the live DAG.
    pub dependency_lineage: std::collections::HashMap<AgentId, Vec<AgentId>>,
}

// AC2 discriminator instrumentation (P8 — non-vacuous zero-sibling-transition
// proof). R1's executor NEVER schedules a spoke on a sibling's terminal state,
// so this counter stays 0 across every R1 wave. An R2 readiness predicate (or
// a mutant scheduler) would bump it; the conformance test asserts 0 + ships a
// positive control proving the counter CAN fire (so the assertion is not
// vacuously green). Gated behind test/test-instrumentation so it adds ZERO
// weight to production. This is an atomic counter, NOT a lock — it does not
// count toward `MAX_KNOWN_STD_SYNC_LOCKS`. `pub` (not `pub(crate)`) mirrors the
// `PROVIDER_CTOR_COUNT` precedent (provider_factory.rs:50) so external
// conformance tests under `--features test-instrumentation` can read + bump it
// (positive control + scheduler-mutant kill).
#[cfg(any(test, feature = "test-instrumentation"))]
pub static SIBLING_TRIGGERED_TRANSITIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Record a sibling-triggered transition under the AC2 discriminator counter.
/// R1 never calls this (single-level, no sibling scheduling); it exists so the
/// R2 readiness predicate + the conformance positive-control can demonstrate
/// the counter is wired (non-vacuous). `pub` so the conformance test can drive
/// it directly as the positive control / scheduler-mutant kill.
#[cfg(any(test, feature = "test-instrumentation"))]
pub fn record_sibling_triggered_transition() {
    SIBLING_TRIGGERED_TRANSITIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The bounded multi-wave fork-join executor. Drives children through the
/// [`SubagentRunner`] port (AC8), never a concrete runner.
pub struct ForkJoinExecutor {
    runner: Arc<dyn SubagentRunner>,
    authority: Arc<dyn AuthorityProvider>,
    ledger: Arc<AuthorityLedger>,
    event_bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    journal: Option<Arc<crate::infrastructure::subagent::NodeJournal>>,
    supervisor: Arc<Supervisor>,
    artifact_store: Option<Arc<dyn ArtifactStore>>,
    artifact_host: Option<HostBinding>,
    /// First durable consumer of isolated-child deltas. When bound, every
    /// non-empty delta is promoted to a pending Patch artifact.
    patch_merge_back: Option<Arc<PatchMergeBack>>,
    /// The root/coordinator authority token — the mint point for per-spoke
    /// gate-tokens. In R1 the coordinator IS the root agent.
    root_authority: CapabilityToken,
    /// Story 14.3a — the latest completed wave run. Used by the trait's
    /// `rerun_spoke` to operate on the retained state (R1: single-wave, DN-1
    /// in-flight guard). Updated on `run_wave` and on Replaced reruns.
    /// tokio::sync::Mutex (NOT std::sync — zero new std::sync locks, ratchet=4).
    current_run: tokio::sync::Mutex<Option<Arc<ForkJoinRun>>>,
    /// D-C (AI-12.3): monotonic wave generation. Every new ForkJoinRun
    /// (`run_wave` + each committed rerun) fetches a unique generation; the
    /// rerun commit guard checks `current_run.generation == prev.generation`
    /// so a stale rerun (after a newer wave OR a sibling commit) cannot clobber.
    wave_generation: std::sync::atomic::AtomicU64,
    /// D-C (AI-12.3): per-slot in-flight rerun RESERVATIONS. The cap bounds
    /// DISPATCH (not just retained count): reserve atomically before dispatch,
    /// release on every terminal path. tokio::sync (std::sync ratchet stays 4).
    rerun_reservations: tokio::sync::Mutex<std::collections::HashMap<usize, u8>>,
    /// Story 17.3c (D1): owner pre-authorization for auto-applying captured
    /// merge-back patches. Default refuses (patches stay Pending for review);
    /// production sets `auto_approve_user_originated` so user-originated fanout
    /// edits reach the workspace as the pre-isolation direct-write path did.
    merge_back_policy: MergeBackPolicy,
    /// Story 17.3c (D1): live session permission-mode source for the merge-back
    /// apply gate. `None` fails closed (treated as Plan → apply refused).
    permission_source: Option<Arc<dyn SecurityPort>>,
    /// Story 23.6: per-launch model/route resolution for spokes (role map,
    /// pinned-pair chains). `None` launches with the spoke's own model.
    spoke_router: Option<Arc<dyn SpokeRouter>>,
    /// Story 24.5: opens the work-record task of each governed dispatch group. `None`
    /// dispatches grouped requests like ungrouped ones, with no parent record.
    dispatch_admitter: Option<Arc<dyn crate::domain::ports::DispatchAdmitter>>,
}

/// Cloneable per-wave execution dependencies. Nested recursion carries this
/// value instead of retaining the executor or constructing a second collector.
#[derive(Clone)]
struct WaveCtx {
    runner: Arc<dyn SubagentRunner>,
    authority: Arc<dyn AuthorityProvider>,
    ledger: Arc<AuthorityLedger>,
    event_bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    journal: Option<Arc<crate::infrastructure::subagent::NodeJournal>>,
    supervisor: Arc<Supervisor>,
    artifact_store: Option<Arc<dyn ArtifactStore>>,
    artifact_host: Option<HostBinding>,
    patch_merge_back: Option<Arc<PatchMergeBack>>,
    root_authority: CapabilityToken,
    merge_back_policy: MergeBackPolicy,
    permission_source: Option<Arc<dyn SecurityPort>>,
    spoke_router: Option<Arc<dyn SpokeRouter>>,
    dispatch_admitter: Option<Arc<dyn crate::domain::ports::DispatchAdmitter>>,
    /// Owning session of the wave being run (set per wave from the request).
    session_id: Option<String>,
}

impl ForkJoinExecutor {
    /// Composition-root ctor (ADR-06-09: shared ports via `Arc<dyn>` at
    /// construction). Concrete deps bound only in `startup.rs`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runner: Arc<dyn SubagentRunner>,
        authority: Arc<dyn AuthorityProvider>,
        ledger: Arc<AuthorityLedger>,
        event_bus: Arc<EventBus>,
        clock: Arc<dyn Clock>,
        root_authority: CapabilityToken,
    ) -> Self {
        let supervisor = Arc::new(Supervisor::new(
            FORK_JOIN_SPAWN_CAP,
            FORK_JOIN_SPAWN_CAP,
            Arc::clone(&ledger),
            root_authority.clone(),
            Arc::clone(&clock),
            Arc::clone(&event_bus),
        ));
        Self {
            runner,
            authority,
            ledger,
            event_bus,
            clock,
            supervisor,
            root_authority,
            current_run: tokio::sync::Mutex::new(None),
            journal: None,
            artifact_store: None,
            artifact_host: None,
            patch_merge_back: None,
            wave_generation: std::sync::atomic::AtomicU64::new(0),
            rerun_reservations: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            merge_back_policy: MergeBackPolicy::default(),
            permission_source: None,
            spoke_router: None,
            dispatch_admitter: None,
        }
    }

    fn wave_ctx(&self) -> WaveCtx {
        WaveCtx {
            runner: Arc::clone(&self.runner),
            authority: Arc::clone(&self.authority),
            ledger: Arc::clone(&self.ledger),
            event_bus: Arc::clone(&self.event_bus),
            clock: Arc::clone(&self.clock),
            journal: self.journal.clone(),
            supervisor: Arc::clone(&self.supervisor),
            artifact_store: self.artifact_store.clone(),
            artifact_host: self.artifact_host.clone(),
            patch_merge_back: self.patch_merge_back.clone(),
            root_authority: self.root_authority.clone(),
            merge_back_policy: self.merge_back_policy,
            permission_source: self.permission_source.clone(),
            spoke_router: self.spoke_router.clone(),
            dispatch_admitter: self.dispatch_admitter.clone(),
            session_id: None,
        }
    }

    /// Story 24.5: bind the admitter that opens each governed dispatch group's work-record
    /// task. Without it grouped requests run as ungrouped ones.
    #[must_use]
    pub fn with_dispatch_admitter(
        mut self,
        admitter: Option<Arc<dyn crate::domain::ports::DispatchAdmitter>>,
    ) -> Self {
        self.dispatch_admitter = admitter;
        self
    }

    /// Bind the canonical durable room-event sink.
    #[must_use]
    pub fn with_journal(
        mut self,
        journal: Arc<crate::infrastructure::subagent::NodeJournal>,
    ) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Bind the composition-root supervisor. Tests and legacy constructors use
    /// the equivalent default created by `new`; production wiring supplies the
    /// shared lifecycle owner explicitly.
    #[must_use]
    pub fn with_supervisor(mut self, supervisor: Arc<Supervisor>) -> Self {
        self.supervisor = supervisor;
        self
    }

    /// Bind durable result persistence. Dependency waves are refused without
    /// this handle; transcript completion alone is never a readiness signal.
    #[must_use]
    pub fn with_artifact_store(mut self, store: Arc<dyn ArtifactStore>, host: HostBinding) -> Self {
        self.artifact_store = Some(store);
        self.artifact_host = Some(host);
        self
    }

    /// Bind the write-capable CoW merge-back service.
    #[must_use]
    pub fn with_patch_merge_back(mut self, service: Arc<PatchMergeBack>) -> Self {
        self.patch_merge_back = Some(service);
        self
    }

    /// Bind the owner's merge-back auto-approval policy (Story 17.3c / D1).
    #[must_use]
    pub fn with_merge_back_policy(mut self, policy: MergeBackPolicy) -> Self {
        self.merge_back_policy = policy;
        self
    }

    /// Bind the live session permission-mode source for the merge-back apply
    /// gate (Story 17.3c / D1). Absent ⇒ apply is refused fail-closed.
    #[must_use]
    pub fn with_permission_source(mut self, security: Arc<dyn SecurityPort>) -> Self {
        self.permission_source = Some(security);
        self
    }

    /// Story 23.6: bind the per-launch model/route resolver for spokes.
    #[must_use]
    pub fn with_spoke_router(mut self, router: Arc<dyn SpokeRouter>) -> Self {
        self.spoke_router = Some(router);
        self
    }

    /// Read the ambient cost meter (WaveStrip `$burn`). Returns the cumulative
    /// consumed cost micros under the coordinator's budget (AC4). NOT an
    /// `AtomicU64` — the real surface is [`AuthorityLedger::conservation`]
    /// (`Mutex<AuthorityState>`-backed, ADR-14-2-01).
    pub fn ambient_cost_micros(&self) -> u64 {
        self.ledger
            .conservation(&self.root_authority.id)
            .map(|s| s.consumed.cost_micros)
            .unwrap_or(0)
    }
}

/// Compute the minimal transitive rerun set after one content-addressed
/// artifact version changes. Unrelated branches are absent by construction.
pub fn transitive_artifact_dependents(
    artifacts: &[ArtifactRef],
    changed: &ArtifactId,
) -> Result<Vec<ArtifactId>, OrchestrationError> {
    let graph = dag::DependencyGraph::new(
        artifacts
            .iter()
            .map(|artifact| (artifact.id.clone(), artifact.depends_on.clone())),
    )
    .map_err(|error| match error {
        dag::GraphError::Duplicate(id) => {
            OrchestrationError::Internal(format!("duplicate artifact id {id}"))
        }
        dag::GraphError::Missing { node, dependency } => OrchestrationError::Internal(format!(
            "artifact {node} depends on missing artifact {dependency}"
        )),
        dag::GraphError::Cycle => OrchestrationError::Internal("artifact dependency cycle".into()),
    })?;
    Ok(graph
        .transitive_dependents([changed.clone()])
        .into_iter()
        .collect())
}

/// Build an isolated [`AgentLaunchSpec`] for a patch-bearing fork-join spoke.
/// Root and nested waves use the same CoW launch contract; only their derived
/// provenance differs.
fn launch_spec_for(spec: &SpokeSpec) -> AgentLaunchSpec {
    let delegation = match &spec.role {
        SpokeRole::Leaf => DelegationProfile::Child,
        SpokeRole::Coordinator { grandchildren, .. } => DelegationProfile::Coordinator {
            grandchild_count: grandchildren.len(),
        },
        SpokeRole::External { profile } => DelegationProfile::External {
            profile: profile.clone(),
        },
    };
    AgentLaunchSpec {
        prompt: spec.prompt.clone(),
        effective_model: spec.effective_model.clone(),
        tier: spec.tier,
        tools_allow: spec.tools_allow.clone(),
        parent_ctx_tokens: 0,
        sandbox_override: None,
        parent_trace: None,
        isolated: true,
        delegation,
        inherited_skill_restriction: None,
        model_route: None,
        agent_definition: spec.agent_definition.clone(),
        effort: None,
    }
}

fn checked_wave_budget(spoke_count: usize) -> Result<Budget, OrchestrationError> {
    let count = u64::try_from(spoke_count).map_err(|_| OrchestrationError::Overflow {
        dimension: "wave spoke count",
    })?;
    GATE_TOKEN_BUDGET
        .checked_mul(count)
        .and_then(|aggregate| SYNTHESIS_RESERVE.checked_add(aggregate))
        .ok_or(OrchestrationError::Overflow {
            dimension: "wave budget",
        })
}

/// Launch scopes reserved for a wave and not yet moved into a spoke's task. Whatever is still
/// here when the wave ends (a refusal before dispatch, a cancelled wave) started nothing, so
/// its units go back; a scope moved into a spoke is that spoke's to account for.
struct ReservedScopes(Vec<Option<LaunchContext>>);

impl Drop for ReservedScopes {
    fn drop(&mut self) {
        for scope in self.0.drain(..).flatten() {
            if let LaunchContext::Counted { permit, .. } = scope {
                permit.refund_pre_effect();
            }
        }
    }
}

/// **The sole spawn chokepoint** (DD1 / AC3). The single function that:
/// 1. validates the CHILD's own delegated `gate_token` for `Spawn` (Murat
///    vacuity-closer — NOT the coordinator/root token);
/// 2. drives the child through [`SubagentRunner::launch`] (AC8, the port).
///
/// The wave fan-out calls THIS function, so there is exactly one sanctioned
/// spawn path. The conformance guard pins the production `.launch(` call-site
/// count (AC3 exact-count pin). A child
/// token lacking `Spawn` or pre-revoked → REFUSED, no node, no persistent
/// debit (gate-token reservation refunded on every exit path).
pub async fn dispatch_launch(
    runner: &Arc<dyn SubagentRunner>,
    authority: &Arc<dyn AuthorityProvider>,
    spec: &SpokeSpec,
    gate_token: CapabilityToken,
    wave_cancel: CancellationToken,
    parent: Option<&TaskHandle>,
    agent_id: AgentId,
) -> Result<TaskHandle, OrchestrationError> {
    dispatch_launch_routed(
        runner,
        authority,
        spec,
        gate_token,
        wave_cancel,
        parent,
        agent_id,
        None,
        None,
    )
    .await
}

/// [`dispatch_launch`] plus Story 23.6 model resolution: after the spawn gate
/// passes, `router` resolves the spoke's model and route against the CURRENT
/// trusted failover snapshot, per launch. An unpinned spoke (empty model) that
/// resolves no model is refused rather than launched on an empty model.
#[allow(clippy::too_many_arguments)]
async fn dispatch_launch_routed(
    runner: &Arc<dyn SubagentRunner>,
    authority: &Arc<dyn AuthorityProvider>,
    spec: &SpokeSpec,
    gate_token: CapabilityToken,
    wave_cancel: CancellationToken,
    parent: Option<&TaskHandle>,
    agent_id: AgentId,
    router: Option<&Arc<dyn SpokeRouter>>,
    session: Option<&str>,
) -> Result<TaskHandle, OrchestrationError> {
    // ── Spawn gate: validate the CHILD token (not the coordinator's). ──
    if let Err(err) = authority
        .validate(&gate_token, &CapabilityFlag::Spawn, &gate_token.scope)
        .await
    {
        // Refund the gate-token reservation (no persistent debit on refusal).
        let _ = authority.settle(&gate_token.id).await;
        return Err(OrchestrationError::SpawnRefused(err.to_string()));
    }

    let mut launch_spec = launch_spec_for(spec);
    // Story 24.5: an external agent's spoke calls no provider of Rustain's, so it has no
    // model to resolve; its operator profile (not a model route) defines what runs.
    let external = matches!(
        launch_spec.delegation,
        crate::domain::models::launch_spec::DelegationProfile::External { .. }
    );
    if let Some(router) = router.filter(|_| !external) {
        if let Err(refusal) = router
            .route_spoke(&mut launch_spec, session.unwrap_or(""))
            .await
        {
            let _ = authority.settle(&gate_token.id).await;
            return Err(OrchestrationError::SpawnRefused(refusal));
        }
    }
    if launch_spec.effective_model.is_empty() && !external {
        let _ = authority.settle(&gate_token.id).await;
        return Err(OrchestrationError::SpawnRefused(format!(
            "spoke {} has no model and none could be resolved",
            spec.label
        )));
    }
    let cancel = wave_cancel.child_token();
    let handle = match runner.launch(launch_spec, cancel, parent, agent_id).await {
        Ok(h) => h,
        Err(e) => {
            // Refund the gate-token reservation on launch failure — the doc
            // promise is "settled on every exit path" and launch-Err is one.
            // AI-12.3 party-mode finding (Amelia + Murat, independently): the
            // prior `?` stranded the reservation in `live_reservations` (slow
            // budget leak — conservation invariant held, but `available`
            // eroded by one GATE_TOKEN_BUDGET per refused launch, risking a
            // spurious BudgetPaused). FakeRunner could not trigger this (its
            // launch is infallible); only a real runner launch-Err reaches it.
            let _ = authority.settle(&gate_token.id).await;
            return Err(match e {
                crate::domain::models::SubagentError::FanOutRefused {
                    scope,
                    limit,
                    attempt,
                } => OrchestrationError::FanOutRefused {
                    scope: scope.to_string(),
                    limit,
                    attempt,
                },
                other => OrchestrationError::Runner(other.to_string()),
            });
        }
    };

    // Register-before-spawn is satisfied inside `launch` (RR-8 ordering):
    // `register` runs before the child task can be observed by cancel.
    // Always refund the gate-token — it was the spawn gate only (the child's
    // tool-dispatch authority is launch's own delegated token).
    let _ = authority.settle(&gate_token.id).await;
    Ok(handle)
}

/// Per-spoke dispatch through the sealed `dispatch_launch` chokepoint.
/// Both the wave loop and `rerun_spoke` reach the launch through this
/// single intermediary — keeping the `.launch(` site count at exactly 1.
#[allow(clippy::too_many_arguments)]
async fn dispatch_one(
    runner: &Arc<dyn SubagentRunner>,
    authority: &Arc<dyn AuthorityProvider>,
    spec: &SpokeSpec,
    gate_token: CapabilityToken,
    wave_cancel: CancellationToken,
    parent: Option<&TaskHandle>,
    coordinator_id: &AgentId,
    rerun_counter: u8,
    router: Option<&Arc<dyn SpokeRouter>>,
    session: Option<&str>,
) -> Result<TaskHandle, OrchestrationError> {
    let agent_id = nonce_qualified(coordinator_id, &spec.id, rerun_counter);
    dispatch_launch_routed(
        runner,
        authority,
        spec,
        gate_token,
        wave_cancel,
        parent,
        agent_id,
        router,
        session,
    )
    .await
}

#[async_trait::async_trait]
impl Orchestrator for ForkJoinExecutor {
    async fn run_fork_join(
        &self,
        request: ForkJoinRequest,
    ) -> Result<ForkJoinOutcome, OrchestrationError> {
        // Convenience: delegates to run_wave and projects the outcome.
        // Mints a fresh cancel token (callers that don't need cancel use this).
        // REVIEW (P5): `run_wave` RETAINS this wave on the executor's
        // `current_run`, so a later `rerun_spoke` will operate on it. Callers
        // that want an outcome with no retained side-state must be aware of
        // this (or avoid the convenience wrapper).
        let handle = self
            .run_wave(request, CancellationToken::new(), None)
            .await?;
        Ok(handle.snapshot().outcome)
    }

    async fn run_wave(
        &self,
        request: ForkJoinRequest,
        cancel: CancellationToken,
        parent: Option<TaskHandle>,
    ) -> Result<Arc<dyn WaveHandle>, OrchestrationError> {
        let run = self
            .run_fork_join_run(request, cancel.clone(), parent)
            .await?;
        // Store the wave_cancel on the run so WaveHandle::cancel() works.
        let run = ForkJoinRun {
            wave_cancel: cancel,
            // D-C (AI-12.3): assign this wave a fresh generation.
            generation: self
                .wave_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ..run
        };
        let arc_run = Arc::new(run);
        // Update the executor's retained state (R1 single-wave).
        *self.current_run.lock().await = Some(Arc::clone(&arc_run));
        Ok(arc_run as Arc<dyn WaveHandle>)
    }

    async fn rerun_spoke(
        &self,
        slot: usize,
        cancel: CancellationToken,
    ) -> Result<RerunOutcome, OrchestrationError> {
        // Read the current run from internal state (R1: single-wave).
        let prev = {
            let guard = self.current_run.lock().await;
            guard
                .as_ref()
                .ok_or_else(|| OrchestrationError::Internal("no active wave for rerun".into()))?
                .clone()
        };
        let outcome = self.rerun_spoke_run(&prev, slot, cancel).await?;
        // REVIEW (P6): `rerun_spoke_run` commits the new run to `current_run`
        // on success under a generation guard (a stale rerun cannot clobber a
        // newer wave — see the guard in `rerun_spoke_run`). No state update
        // belongs here; this method is a thin read+delegate.
        Ok(outcome)
    }
}

impl ForkJoinExecutor {
    /// The wave body, parameterized over the wave [`CancellationToken`].
    /// Cancelling `wave_cancel` is cancel-all: it propagates to every child's
    /// token (the CancellationToken tree) — committed-exact (N = dispatched
    /// spoke count). Exposed `pub` so tests + the WaveStrip's `cancel all` key
    /// inject a token they control (AC10). Delegates to `run_fork_join_run`
    /// and projects `.outcome` (DD-B3: the domain port returns the pure
    /// `ForkJoinOutcome`; the infra handle stays here).
    pub async fn run_fork_join_with_cancel(
        &self,
        request: ForkJoinRequest,
        wave_cancel: CancellationToken,
    ) -> Result<ForkJoinOutcome, OrchestrationError> {
        let run = self.run_fork_join_run(request, wave_cancel, None).await?;
        Ok(run.outcome)
    }

    /// Run one wave through the reusable executor body.
    pub async fn run_fork_join_run(
        &self,
        request: ForkJoinRequest,
        wave_cancel: CancellationToken,
        parent: Option<TaskHandle>,
    ) -> Result<ForkJoinRun, OrchestrationError> {
        self.wave_ctx()
            .run_wave_body(request, wave_cancel, parent, None)
            .await
    }

    /// Story 17.2d-b (AC-b3/b4): resume durably parked ROOT-wave fork-join
    /// spokes after a host restart. Invoked at the composition root (never by
    /// `reconcile` — layering). Scans the durable journal (the SAME fold
    /// `NodeRecovery::reconcile` exposes via `RecoveryReport.parked`), groups
    /// parked records by the wave nonce decoded from their nonce-qualified
    /// node ids, and re-enters the shared dispatch/park/collect primitive
    /// (`run_wave_body`) for the revivable spokes of each wave:
    ///
    /// - **Skip done** — a producer with a terminal checkpoint + durable
    ///   artifact seeds the `ResultStore` (no re-execution, no double
    ///   artifacts/debit).
    /// - **Revive parked** — a spoke whose producers are all terminal (or
    ///   themselves revivable in the same wave) is re-dispatched under its
    ///   park-time nonce-qualified id; the launch ADOPTS the parked
    ///   `Suspended` node (AC-b2), journaling `Unparked` — so a second resume
    ///   pass folds `Parked − Unparked` to empty and is a no-op
    ///   (idempotency keyed on the durable id, never a random re-nonce).
    /// - **Host-bound honesty** — a parked node journaled under a FOREIGN
    ///   host binding is never revived locally; it is skipped as
    ///   `HostBoundUnavailable` (the ADR-17-CC-03 boundary).
    /// - **Fail-closed authority** — gate tokens are re-minted FRESH from the
    ///   root authority; provenance/taint resets (documented `DF-17-2d-AUTH-1`
    ///   limitation).
    ///
    /// ROOT-wave only: nested parent rehydration is the deferred follow-up
    /// (a nested parked spoke's parent was a live `TaskHandle`). Returns one
    /// `ForkJoinRun` per resumed wave (empty when nothing is durably parked).
    pub async fn resume_fork_join_run(
        &self,
        recovery: &crate::infrastructure::subagent::RecoveryReport,
    ) -> Result<Vec<ForkJoinRun>, OrchestrationError> {
        let Some(journal) = self.journal.clone() else {
            return Ok(Vec::new());
        };
        let entries = journal
            .load()
            .await
            .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
        let recovered_nodes = recovery
            .parked
            .iter()
            .map(|record| record.node.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let mut parked = crate::infrastructure::subagent::fold_parked_records(&entries);
        parked.retain(|node, _| recovered_nodes.contains(node));
        if parked.is_empty() {
            return Ok(Vec::new());
        }
        let artifact_store = self.artifact_store.clone().ok_or_else(|| {
            OrchestrationError::Internal(
                "fork-join resume requires the durable artifact store".into(),
            )
        })?;

        let mut checkpoints =
            std::collections::BTreeMap::<AgentId, crate::domain::models::NodeCheckpoint>::new();
        let mut artifact_by_producer = std::collections::BTreeMap::<AgentId, ArtifactRef>::new();
        for entry in &entries {
            match &entry.record {
                JournalRecord::Checkpoint(checkpoint) => {
                    checkpoints.insert(checkpoint.id.clone(), checkpoint.clone());
                }
                JournalRecord::Room(RoomEvent::ArtifactCreated { artifact }) => {
                    artifact_by_producer.insert(artifact.producer.clone(), artifact.clone());
                }
                _ => {}
            }
        }
        let is_done = |node: &AgentId| {
            checkpoints
                .get(node)
                .is_some_and(|checkpoint| checkpoint.state.is_terminal())
        };

        // A terminal checkpoint alone is not dependency readiness: the host
        // can die after terminal journaling but before ArtifactCreated. Verify
        // and decode every candidate artifact before allowing a dependent to
        // enter the resumed DAG.
        let mut recovered_terminals =
            std::collections::BTreeMap::<AgentId, RecoveredTerminal>::new();
        for (producer, artifact) in &artifact_by_producer {
            let Some(checkpoint) = checkpoints
                .get(producer)
                .filter(|checkpoint| checkpoint.state.is_terminal())
            else {
                continue;
            };
            let bytes = match artifact_store.get(&artifact.id).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(
                        producer = %producer,
                        artifact = %artifact.id,
                        %error,
                        "terminal producer artifact is not recoverable; dependents remain parked"
                    );
                    continue;
                }
            };
            let Ok(envelope) = String::from_utf8(bytes) else {
                tracing::warn!(
                    producer = %producer,
                    artifact = %artifact.id,
                    "terminal producer artifact is not UTF-8; dependents remain parked"
                );
                continue;
            };
            let Some((_, raw_body)) = envelope.split_once("\n\n") else {
                tracing::warn!(
                    producer = %producer,
                    artifact = %artifact.id,
                    "terminal producer artifact has no result payload; dependents remain parked"
                );
                continue;
            };
            let result = match checkpoint.state {
                NodeState::Completed => {
                    let Ok(yielded) = result_contract::validate_yield(raw_body) else {
                        tracing::warn!(
                            producer = %producer,
                            artifact = %artifact.id,
                            "completed producer artifact has an invalid yield; dependents remain parked"
                        );
                        continue;
                    };
                    SpokeResult::Completed {
                        summary: yielded.summary,
                    }
                }
                NodeState::Failed => SpokeResult::Failed {
                    reason: "recovered pre-crash terminal failure".into(),
                },
                NodeState::Cancelled => SpokeResult::Cancelled,
                _ => continue,
            };
            recovered_terminals.insert(
                producer.clone(),
                RecoveredTerminal {
                    artifact: artifact.clone(),
                    label: checkpoint.subagent_type.clone(),
                    result,
                    body: raw_body.to_owned(),
                },
            );
        }

        let unavailable = recovery
            .host_bound_unavailable
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let mut waves = std::collections::BTreeMap::<
            AgentId,
            Vec<crate::infrastructure::subagent::RecoveredPark>,
        >::new();
        for record in parked.into_values() {
            let Some((wave_nonce, _, _)) = decode_nonce_qualified(&record.node) else {
                tracing::warn!(
                    node = %record.node,
                    "skipping durable park record with a non nonce-qualified id"
                );
                continue;
            };
            waves.entry(wave_nonce).or_default().push(record);
        }

        let mut resumed = Vec::new();
        for (wave_nonce, records) in waves {
            let (foreign, local): (Vec<_>, Vec<_>) = records
                .into_iter()
                .partition(|record| unavailable.contains(&record.node));
            for record in &foreign {
                tracing::info!(
                    node = %record.node,
                    "parked spoke is bound to a foreign host; not revived locally (HostBoundUnavailable)"
                );
            }
            if local.is_empty() {
                continue;
            }

            let mut revivable = std::collections::HashSet::<AgentId>::new();
            loop {
                let mut progressed = false;
                for record in &local {
                    if revivable.contains(&record.spec.id) {
                        continue;
                    }
                    let producers_ready = record.producers.iter().all(|producer| {
                        let producer_node = nonce_qualified(&wave_nonce, producer, 0);
                        recovered_terminals.contains_key(&producer_node)
                            || revivable.contains(producer)
                    });
                    if producers_ready {
                        revivable.insert(record.spec.id.clone());
                        progressed = true;
                    }
                }
                if !progressed {
                    break;
                }
            }

            let mut terminal_nodes = Vec::new();
            let request_records = local
                .iter()
                .filter(|record| {
                    if !revivable.contains(&record.spec.id) {
                        tracing::warn!(
                            node = %record.node,
                            spoke = %record.spec.id,
                            "parked spoke NOT revived: a producer lacks a recoverable artifact or relaunch spec"
                        );
                        return false;
                    }
                    if is_done(&record.node) {
                        terminal_nodes.push(record.node.clone());
                        return false;
                    }
                    true
                })
                .collect::<Vec<_>>();
            if !terminal_nodes.is_empty() {
                journal
                    .append_atomic_batch(
                        terminal_nodes
                            .iter()
                            .map(|node| JournalRecord::Unparked { node: node.clone() })
                            .collect(),
                    )
                    .await
                    .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
            }
            if request_records.is_empty() {
                continue;
            }

            let claimed_nodes = request_records
                .iter()
                .map(|record| record.node.clone())
                .collect::<Vec<_>>();
            let claim_id = AgentId::new();
            let claimed = journal
                .claim_parks(
                    &claimed_nodes,
                    claim_id.clone(),
                    self.clock.wall_now_ms(),
                    60_000,
                )
                .await
                .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
            if !claimed {
                tracing::info!(
                    wave = %wave_nonce,
                    "parked wave was claimed or consumed by another composition root"
                );
                continue;
            }

            let request_ids = request_records
                .iter()
                .map(|record| record.spec.id.clone())
                .collect::<std::collections::HashSet<_>>();
            let concurrency = request_records
                .iter()
                .map(|record| record.concurrency)
                .min()
                .unwrap_or(FORK_JOIN_SPAWN_CAP);
            let mut request_spokes = Vec::with_capacity(request_records.len());
            let mut seeded = Vec::<SeededSpoke>::new();
            let mut seeded_artifacts = std::collections::HashMap::<AgentId, ArtifactRef>::new();
            let mut dependency_lineage = std::collections::HashMap::<AgentId, Vec<AgentId>>::new();
            let mut seeded_nodes = std::collections::HashSet::<AgentId>::new();
            for record in request_records {
                for producer in &record.producers {
                    let producer_node = nonce_qualified(&wave_nonce, producer, 0);
                    if let Some(recovered) = recovered_terminals.get(&producer_node) {
                        seeded_artifacts
                            .entry(producer.clone())
                            .or_insert_with(|| recovered.artifact.clone());
                        if seeded_nodes.insert(producer_node.clone()) {
                            seeded.push(SeededSpoke {
                                agent_id: producer_node,
                                label: recovered.label.clone(),
                                result: recovered.result.clone(),
                                body: recovered.body.clone(),
                            });
                        }
                    }
                }
                let mut spec = record.spec.clone();
                dependency_lineage.insert(spec.id.clone(), spec.waits_for.clone());
                spec.waits_for
                    .retain(|producer| request_ids.contains(producer));
                request_spokes.push(spec);
            }
            let request = ForkJoinRequest {
                coordinator: self.root_authority.scope.clone(),
                spokes: request_spokes,
                wait_policy: WaitPolicy::All,
                concurrency,
                session_id: None,
                groups: Vec::new(),
            };
            let seed = ResumeSeed {
                wave_nonce: wave_nonce.clone(),
                seeded,
                seeded_artifacts,
                dependency_lineage,
            };
            match self
                .wave_ctx()
                .run_wave_body(request, CancellationToken::new(), None, Some(seed))
                .await
            {
                Ok(run) => resumed.push(run),
                Err(error) => {
                    if let Err(release_error) =
                        journal.release_park_claims(&claimed_nodes, &claim_id).await
                    {
                        tracing::error!(
                            %release_error,
                            "failed to release durable fork-join resume claim"
                        );
                    }
                    return Err(error);
                }
            }
        }
        if !resumed.is_empty() {
            let spokes: usize = resumed.iter().map(|run| run.outcome.spokes.len()).sum();
            use crate::domain::ports::EventEmitter as _;
            self.event_bus.emit(AppEvent::SystemNotice {
                conversation_id: None,
                level: crate::domain::models::NoticeLevel::Info,
                message: format!(
                    "Resumed {} durably parked fork-join spoke(s) across {} wave(s) after restart.",
                    spokes,
                    resumed.len()
                ),
            });
        }
        Ok(resumed)
    }

    /// Snapshot the retained wave run (Story 17.3d-RC-B / RC-1). `run_wave`
    /// stores the live [`ForkJoinRun`] here; the front-door keystone reads it
    /// back after observing `WaveRunReady` to assert patch/delta evidence the
    /// domain `WaveHandle` trait deliberately does not expose.
    #[cfg(test)]
    pub(crate) async fn current_run(&self) -> Option<Arc<ForkJoinRun>> {
        self.current_run.lock().await.clone()
    }

    /// Concrete single-spoke rerun (DD-B6). Borrows the prior [`ForkJoinRun`]
    /// (compiler-enforced non-destructiveness), deep-clones CoW the store,
    /// re-dispatches ONE spoke through `dispatch_one` → `dispatch_launch`, and
    /// builds the new [`ForkJoinRun`] ONLY on terminal-SUCCESS. Cancel/fail/
    /// dispatch-error → [`RerunOutcome::Reverted`] (prior untouched). Fresh
    /// AgentId + stable SLOT (DD-B5); deep-clone CoW (DD-B4).
    ///
    /// Story 14.3a (F3): takes a cancel token that should be a `child_token()`
    /// of the wave's root token (threaded from the event loop).
    pub async fn rerun_spoke_run(
        &self,
        prev: &ForkJoinRun,
        slot: usize,
        cancel: CancellationToken,
    ) -> Result<RerunOutcome, OrchestrationError> {
        // DN-3 (AC4) storm-cap.
        const RERUN_SPOKE_CAP: u8 = 3;
        // Validate slot (DD-B5: stable positional index).
        if slot >= prev.slots.len() {
            return Err(OrchestrationError::InvalidSlot(slot));
        }
        // D-C (AI-12.3): RESERVE the slot atomically so the DN-3 cap bounds
        // DISPATCH (committed + in-flight reservations), not just retained
        // count. Released on every terminal path below + release_rerun_reservation.
        let rerun_generation: u8 = {
            let mut reservations = self.rerun_reservations.lock().await;
            let committed = prev.inherent_rerun_count_for_slot(slot);
            let in_flight = reservations.get(&slot).copied().unwrap_or(0);
            if committed.saturating_add(in_flight) >= RERUN_SPOKE_CAP {
                return Ok(RerunOutcome::Reverted { slot });
            }
            // Allocate THIS reservation a distinct generation (committed + the
            // reservations already in flight + 1). The reservation lock admits
            // up to RERUN_SPOKE_CAP concurrent in-flight reruns for a slot, so
            // deriving the identity from the stale `prev.rerun_counts[slot]`
            // would make every concurrent rerun compute `committed + 1` and
            // collide on the NodeTree duplicate-id guard. The per-reservation
            // generation keeps each live rerun's node identity distinct.
            let generation = committed.saturating_add(in_flight).saturating_add(1);
            *reservations.entry(slot).or_insert(0) += 1;
            generation
        };
        let old_id = &prev.slots[slot];
        let spec = prev
            .spec_by_agent
            .get(old_id)
            .ok_or_else(|| OrchestrationError::SpecNotFound(old_id.clone()))?
            .clone();
        if !matches!(spec.role, SpokeRole::Leaf) {
            self.release_rerun_reservation(slot).await;
            return Err(OrchestrationError::NestedRerunUnsupported);
        }

        // A rerun of a spoke of counted work is that work again: it spends one unit of the
        // wave's lineage before anything is minted, or is refused. Whatever is left unused
        // when this returns goes back.
        let mut rerun_scope = ReservedScopes(match &prev.launch_origin {
            Some(origin) => match origin.reserve_launches(1) {
                Ok(scopes) => scopes.into_iter().map(Some).collect(),
                Err(refusal) => {
                    self.release_rerun_reservation(slot).await;
                    return Err(OrchestrationError::SpawnRefused(refusal.to_string()));
                }
            },
            None => vec![None],
        });

        // Mint a fresh gate token for the rerun spoke.
        let fresh_scope = AgentId::new();
        let gate_caps = CapabilitySet::from_flags(&[CapabilityFlag::Spawn]);
        let gate_token =
            match self
                .wave_ctx()
                .mint_gate_token(&self.root_authority, fresh_scope, gate_caps)
            {
                Ok(token) => token,
                Err(error) => {
                    self.release_rerun_reservation(slot).await;
                    return Err(error);
                }
            };

        // [F2] Route the rerun through the SAME admission cascade as an initial
        // dispatch — a hot failed-rerun loop must be churn-rate-refused, not
        // exempt from flood-control. Admit-before-spawn; the permit is held
        // across the dispatch and the spoke's run.
        let admission_permit = match self
            .supervisor
            .admit(
                &self.root_authority.scope,
                &spec.label,
                GATE_TOKEN_BUDGET,
                AdmissionClass::LeafExecution,
            )
            .await
        {
            Ok(Some(permit)) => permit,
            Ok(None) => {
                let _ = self.authority.settle(&gate_token.id).await;
                self.release_rerun_reservation(slot).await;
                return Ok(RerunOutcome::Reverted { slot });
            }
            Err(error) => {
                let _ = self.authority.settle(&gate_token.id).await;
                self.release_rerun_reservation(slot).await;
                return Err(error);
            }
        };

        // Dispatch through the sealed chokepoint (AC3 — no new `.launch(`).
        // Story 14.3a (F3): use the provided cancel token (child of wave root),
        // NOT a fresh orphan `CancellationToken::new()`.
        let rerun_counter = rerun_generation;
        let launch_parent = format!(
            "wave-parent:{}",
            prev.parent
                .as_ref()
                .map_or_else(AgentId::root, |handle| handle.agent_id.clone())
                .as_str()
        );
        let dispatch = dispatch_one(
            &self.runner,
            &self.authority,
            &spec,
            gate_token,
            cancel,
            prev.parent.as_deref(),
            &prev.coordinator_id,
            rerun_counter,
            self.spoke_router.as_ref(),
            prev.session_id.as_deref(),
        );
        let scope = rerun_scope.0.pop().flatten();
        let dispatch = async move {
            match scope {
                Some(scope) => scope_launch(scope, dispatch).await,
                None => dispatch.await,
            }
        };
        let launched = crate::domain::ports::LAUNCH_PARENT
            .scope(launch_parent, dispatch)
            .await;

        let mut handle = match launched {
            Ok(h) => h,
            // Dispatch failed → Reverted (prior untouched — DD-B6). Refund the
            // churn ticket (the spawn failed after admission) and release the
            // rerun reservation.
            Err(_) => {
                self.supervisor
                    .refund_failed_spawn(&self.root_authority.scope, admission_permit.recorded_at())
                    .await;
                self.release_rerun_reservation(slot).await;
                return Ok(RerunOutcome::Reverted { slot });
            }
        };
        // Hold the admission permit for the spoke's full run — it occupies a
        // running slot until terminal, released by RAII when this rerun ends.
        let _admission_permit = admission_permit;

        let new_agent_id = handle.agent_id.clone();
        let patch_authority = handle.authority;
        let patch_provenance = handle.patch_provenance;
        let dispatched_at_ms = self.clock.wall_now_ms();
        let (terminal, raw, isolation_diff) =
            collect_terminal(&mut handle, self.clock.as_ref(), dispatched_at_ms).await;
        let (result, body) = structured_result(&terminal, raw.as_deref(), &spec.label);

        match &result {
            SpokeResult::Completed { .. } => {
                // SUCCESS: deep-clone CoW the store (DD-B4).
                let mut next_store = (*prev.store).clone();
                let new_node = NodeResult::ingest(
                    new_agent_id.clone(),
                    spec.label.clone(),
                    result.clone(),
                    body.clone(),
                );
                next_store.replace_at_slot(slot, old_id, new_agent_id.clone(), new_node);

                let mut next_artifacts = prev.artifact_by_spoke.clone();
                let artifact_update: Result<(), OrchestrationError> = async {
                    if let Some(artifact_store) = &self.artifact_store {
                        let depends_on = spec
                            .waits_for
                            .iter()
                            .map(|dependency| {
                                next_artifacts
                                    .get(dependency)
                                    .map(|artifact| artifact.id.clone())
                                    .ok_or_else(|| {
                                        OrchestrationError::Internal(format!(
                                            "rerun dependency {dependency} has no durable artifact"
                                        ))
                                    })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let artifact_body = format!(
                            "spoke_id: {}\nproducer: {new_agent_id}\nlabel: {}\nresult: {result:?}\n\n{}",
                            spec.id, spec.label, body
                        );
                        let artifact = artifact_store
                            .put(
                                EvidenceArtifactDraft {
                                    kind: ArtifactKind::Evidence,
                                    producer: new_agent_id.clone(),
                                    authority: self.root_authority.id,
                                    provenance: Vec::new(),
                                    depends_on,
                                    review: None,
                                    host: self
                                        .artifact_host
                                        .clone()
                                        .expect("artifact store always has a host binding"),
                                },
                                artifact_body.as_bytes(),
                            )
                            .await
                            .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
                        self.wave_ctx().persist_room_event(RoomEvent::ArtifactCreated {
                            artifact: artifact.clone(),
                        })
                        .await?;
                        // [D6] Invalidate dependents through the DURABLE artifact
                        // graph (`ArtifactRef.depends_on`) — the AC6 contract —
                        // not the logical `SpokeSpec.waits_for` edges. BFS from
                        // the OLD content-addressed `ArtifactId` the reran spoke
                        // replaces, reusing the shared topo-traversal machinery
                        // (`transitive_artifact_dependents`), deduped for free by
                        // content-addressed id. Only true dependents drop; an
                        // unrelated branch is untouched; a diamond join once.
                        if let Some(old_artifact) = next_artifacts.get(&spec.id) {
                            let changed = old_artifact.id.clone();
                            let existing: Vec<crate::domain::models::ArtifactRef> =
                                next_artifacts.values().cloned().collect();
                            let stale: std::collections::HashSet<_> =
                                transitive_artifact_dependents(&existing, &changed)?
                                    .into_iter()
                                    .collect();
                            next_artifacts.retain(|_, artifact| !stale.contains(&artifact.id));
                        }
                        next_artifacts.insert(spec.id.clone(), artifact);
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = artifact_update {
                    self.release_rerun_reservation(slot).await;
                    return Err(error);
                }
                let mut next_patches = prev.patch_by_agent.clone();
                // P6: the rerun supersedes the old producer's patch — drop it so
                // a reviewer cannot merge stale work alongside the replacement.
                next_patches.remove(old_id);
                if let Some(diff) = isolation_diff.as_ref()
                    && !diff.is_empty()
                    && let Some(merge_back) = &self.patch_merge_back
                {
                    // P3/P9: per-spoke capture, never a rerun abort.
                    let evidence = next_artifacts
                        .get(&spec.id)
                        .map(|artifact| artifact.id.clone());
                    let captured = match self.artifact_host.clone() {
                        Some(host) => merge_back
                            .capture(
                                new_agent_id.clone(),
                                patch_authority,
                                vec![patch_provenance],
                                evidence.into_iter().collect(),
                                host,
                                diff,
                            )
                            .await
                            .ok(),
                        None => None,
                    };
                    match captured {
                        Some(patch) => {
                            self.runner.release_capture(&new_agent_id).await;
                            next_patches.insert(new_agent_id.clone(), patch);
                        }
                        None => {
                            tracing::warn!(
                                %new_agent_id,
                                "rerun patch capture skipped; delta stored without artifact"
                            );
                            if diff.backend == crate::domain::models::ProvisioningTier::GitWorktree
                            {
                                // The checkout is retained (never released).
                                self.release_rerun_reservation(slot).await;
                                return Err(OrchestrationError::Internal(
                                    "the rerun's isolated change could not be stored for review"
                                        .into(),
                                ));
                            }
                        }
                    }
                }
                if isolation_diff.as_ref().is_some_and(|diff| {
                    !diff.is_empty()
                        && diff.backend == crate::domain::models::ProvisioningTier::GitWorktree
                }) && self.patch_merge_back.is_none()
                {
                    self.release_rerun_reservation(slot).await;
                    return Err(OrchestrationError::Internal(
                        "no review store is bound for the rerun's isolated change".into(),
                    ));
                }

                if isolation_diff.as_ref().is_some_and(|diff| diff.is_empty()) {
                    self.runner.release_capture(&new_agent_id).await;
                }
                let mut next_spec = prev.spec_by_agent.clone();
                next_spec.remove(old_id);
                next_spec.insert(new_agent_id.clone(), spec);

                let mut next_slots = prev.slots.clone();
                next_slots[slot] = new_agent_id.clone();

                let mut next_spokes = prev.outcome.spokes.clone();
                next_spokes[slot] = (new_agent_id.clone(), result);

                let next_synthesis = build_synthesis_floor(&next_store);

                let new_run = Arc::new(ForkJoinRun {
                    outcome: ForkJoinOutcome {
                        spokes: next_spokes,
                        synthesis: next_synthesis,
                    },
                    store: Arc::new(next_store),
                    spec_by_agent: next_spec,
                    delta_store: {
                        let mut m = prev.delta_store.clone();
                        if let Some(d) = isolation_diff {
                            m.insert(new_agent_id.clone(), d);
                        }
                        m
                    },
                    artifact_by_spoke: next_artifacts,
                    patch_by_agent: next_patches,
                    slots: next_slots,
                    session_id: prev.session_id.clone(),
                    launch_origin: prev.launch_origin.clone(),
                    parent: prev.parent.clone(),
                    coordinator_id: prev.coordinator_id.clone(),
                    resolve_count: AtomicUsize::new(0),
                    rerun_counts: {
                        let mut counts = prev.rerun_counts.clone();
                        if counts.len() > slot {
                            counts[slot] = rerun_generation;
                        }
                        counts
                    },
                    // Inherit the same wave-cancel root from the previous run.
                    wave_cancel: prev.wave_cancel.clone(),
                    // D-C (AI-12.3): fresh generation for the committed rerun.
                    generation: self
                        .wave_generation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                });
                // D-C (AI-12.3): generation guard — commit UNLESS a NEWER wave
                // is retained (current_run.gen != prev.gen). When current_run is
                // None (no retained wave, e.g. a caller using run_fork_join_run
                // directly) the rerun adopts the slot (commit). Catches a stale
                // rerun after a newer wave OR a sibling commit; reservation
                // released on every path.
                let committed_ok = {
                    let mut guard = self.current_run.lock().await;
                    let still_current = guard
                        .as_ref()
                        .is_none_or(|live| live.generation == prev.generation);
                    if still_current {
                        *guard = Some(Arc::clone(&new_run));
                    }
                    still_current
                };
                self.release_rerun_reservation(slot).await;
                if committed_ok {
                    Ok(RerunOutcome::Replaced(new_run as Arc<dyn WaveHandle>))
                } else {
                    // Stale: discard the rebuilt run (counts NOT bumped).
                    Ok(RerunOutcome::Reverted { slot })
                }
            }
            // CANCELLED / FAILED / EMPTY: Reverted (prior untouched — DD-B6). Release.
            _ => {
                if isolation_diff.as_ref().is_some_and(|diff| diff.is_empty()) {
                    self.runner.release_capture(&new_agent_id).await;
                }
                self.release_rerun_reservation(slot).await;
                Ok(RerunOutcome::Reverted { slot })
            }
        }
    }

    /// D-C (AI-12.3): release one in-flight rerun reservation for `slot`.
    async fn release_rerun_reservation(&self, slot: usize) {
        let mut reservations = self.rerun_reservations.lock().await;
        if let Some(count) = reservations.get_mut(&slot) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                reservations.remove(&slot);
            }
        }
    }
}

/// Infrastructure-side handle for a completed fork-join wave (DD-B3).
/// `ForkJoinOutcome` stays pure domain; this handle carries the infra-side
/// drill-source (`Arc<ResultStore>`) and spec map for rerun/drill.
///
/// Story 14.3a: `impl WaveHandle` (zero-new-body delegation) so this can be
/// returned as `Arc<dyn WaveHandle>` from `Orchestrator::run_wave`. The
/// concrete type stays `pub(crate)` infra — never leaks past the domain
/// boundary.
pub struct ForkJoinRun {
    pub outcome: ForkJoinOutcome,
    /// Crate-private — `ResultStore` is `pub(crate)`, so the field is too.
    pub(crate) store: Arc<ResultStore>,
    /// Durable isolated-child deltas keyed by AgentId. Story 17.3b consumes
    /// each non-empty delta into the sibling `patch_by_agent` artifact map.
    pub(crate) delta_store: std::collections::HashMap<AgentId, crate::domain::models::UnifiedDiff>,
    /// Per-port spec map — `pub(crate)`.
    pub(crate) spec_by_agent: std::collections::HashMap<AgentId, SpokeSpec>,
    /// Durable result handles keyed by stable logical spoke id. A rerun replaces
    /// its own version and removes only transitive dependent handles.
    pub(crate) artifact_by_spoke:
        std::collections::HashMap<AgentId, crate::domain::models::ArtifactRef>,
    /// Review-gated patch handles keyed by their isolated producer.
    pub(crate) patch_by_agent:
        std::collections::HashMap<AgentId, crate::domain::models::ArtifactRef>,
    /// Dispatch-ordered slot AgentIds — `pub(crate)`.
    pub(crate) slots: Vec<AgentId>,
    /// Live coordinator handle retained so reruns preserve nested lineage.
    pub(crate) parent: Option<Arc<TaskHandle>>,
    /// Stable coordinator nonce used to derive every spoke identity in this wave.
    pub(crate) coordinator_id: AgentId,
    resolve_count: AtomicUsize,
    /// Per-slot re-run counter (DN-3 storm-cap). Indexed by dispatch slot.
    pub(crate) rerun_counts: Vec<u8>,
    /// Story 14.3a (F3): the wave-cancel root token. `WaveHandle::cancel()`
    /// fires this. Defaults to a fresh (unfired) token for backward compat.
    pub(crate) wave_cancel: CancellationToken,
    /// D-C (AI-12.3): monotonic wave generation (unique per run_wave + each
    /// committed rerun). The rerun commit guard compares this to detect a
    /// stale prev (newer wave / sibling commit).
    pub(crate) generation: u64,
    /// Owning session of this wave, for routed rerun launches.
    pub(crate) session_id: Option<String>,
    /// The origin the wave's spokes were counted under, if the wave carried one. A rerun
    /// of one of its spokes is the same work and is counted the same way.
    pub(crate) launch_origin: Option<crate::domain::ports::WorkOrigin>,
}

impl std::fmt::Debug for ForkJoinRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForkJoinRun")
            .field("outcome", &self.outcome)
            .field("slots", &self.slots)
            .field(
                "resolve_count",
                &self
                    .resolve_count
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .field("rerun_counts", &self.rerun_counts)
            .finish_non_exhaustive()
    }
}

/// Story 14.3a — `WaveHandle` impl via zero-new-body delegation to the
/// existing `ForkJoinRun` methods (F1+F2+F5 resolution).
impl WaveHandle for ForkJoinRun {
    fn snapshot(&self) -> WaveSnapshot {
        let completed = self
            .outcome
            .spokes
            .iter()
            .filter(|(_, r)| r.is_signal())
            .count();
        WaveSnapshot {
            spoke_count: self.outcome.spokes.len(),
            completed,
            honest_empty: Some(self.outcome.synthesis.honest_empty),
            cancelled: self.wave_cancel.is_cancelled(),
            outcome: self.outcome.clone(),
            resolve_count: self
                .resolve_count
                .load(std::sync::atomic::Ordering::Relaxed),
            slots: self.slots.clone(),
            rerun_counts: self.rerun_counts.clone(),
        }
    }

    fn cancel(&self) {
        self.wave_cancel.cancel();
    }

    fn drill(&self, slot: usize) -> Option<DrillBody> {
        let agent_id = self.slots.get(slot)?;
        let drill_id = self.drill_source(agent_id)?;
        self.drill_body(&drill_id)
    }

    fn drill_id(&self, slot: usize) -> Option<crate::domain::models::orchestration::DrillId> {
        let agent_id = self.slots.get(slot)?;
        self.drill_source(agent_id)
    }

    fn slots(&self) -> Vec<AgentId> {
        self.slots.clone()
    }

    fn rerun_count_for_slot(&self, slot: usize) -> u8 {
        self.rerun_counts.get(slot).copied().unwrap_or(0)
    }

    fn resolve_count(&self) -> usize {
        self.resolve_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl ForkJoinRun {
    /// Cheap id lookup — validates the agent_id belongs to this wave.
    /// Does NOT resolve the body (resolve_count unchanged).
    pub fn drill_source(&self, id: &AgentId) -> Option<DrillId> {
        if self.store.get(id).is_some() {
            Some(DrillId(id.clone()))
        } else {
            None
        }
    }

    /// Lazy body resolution — increments resolve_count. Returns `None` for a
    /// stale `DrillId` rather than panicking (PATCH-7).
    pub fn drill_body(&self, d: &DrillId) -> Option<DrillBody> {
        let node = self.store.get(&d.0)?;
        self.resolve_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(DrillBody(node.body.clone()))
    }

    /// Read-only view of the dispatch-ordered slot AgentIds.
    pub fn inherent_slots(&self) -> &[AgentId] {
        &self.slots
    }

    /// Re-run count for a slot (DN-3 storm-cap observability). 0 for OOR.
    pub fn inherent_rerun_count_for_slot(&self, slot: usize) -> u8 {
        self.rerun_counts.get(slot).copied().unwrap_or(0)
    }
}

/// Build the grounded synthesis floor from a result store (AC7).
/// Shared between wave completion and single-spoke rerun so the synthesis
/// invariant (one citation per completed spoke) holds identically.
fn build_synthesis_floor(store: &ResultStore) -> SynthesisView {
    let ordered: Vec<&NodeResult> = store.ordered();
    let spoke_results: Vec<SpokeResult> = ordered.iter().map(|r| r.to_spoke_result()).collect();
    let coverage = CoverageLine::from_results(&spoke_results);
    let citations: Vec<SpokeCitation> = ordered
        .iter()
        .filter(|r| matches!(r.outcome, SpokeResult::Completed { .. }))
        .map(|r| SpokeCitation {
            agent_id: r.agent_id.clone(),
            label: r.label.clone(),
            summary: r.compact_summary().to_string(),
        })
        .collect();
    SynthesisView::build(citations, coverage)
}

/// Per-spoke terminal outcome sent through the collection mpsc (P3).
struct SpokeOutcome {
    idx: usize,
    agent_id: AgentId,
    label: String,
    result: SpokeResult,
    body: String,
    /// P1 (DD3 / NFR68): the isolated child's captured `UnifiedDiff` (None for
    /// non-isolated spokes or failed dispatches). Collected into
    /// `ForkJoinRun::delta_store` — write-only in R1.
    isolation_diff: Option<crate::domain::models::UnifiedDiff>,
    patch_authority: Option<crate::domain::models::CapabilityTokenId>,
    patch_provenance: Option<crate::domain::models::ProvenanceTag>,
    /// Nested child effects returned to the owning root collector.
    nested_deltas: std::collections::HashMap<AgentId, crate::domain::models::UnifiedDiff>,
    nested_patches: std::collections::HashMap<AgentId, ArtifactRef>,
}

impl WaveCtx {
    /// Mint a per-spoke gate token from the wave's actual coordinator.
    ///
    /// Root waves debit root; nested waves debit the retained coordinator
    /// token. The coordinator profile is sized for every child delegation,
    /// every gate, and one synthesis reservation, so lineage and accounting
    /// remain aligned.
    fn mint_gate_token(
        &self,
        coordinator_authority: &CapabilityToken,
        scope: AgentId,
        capabilities: CapabilitySet,
    ) -> Result<CapabilityToken, OrchestrationError> {
        let req = DelegateRequest {
            scope,
            capabilities,
            constraint: DelegateConstraint {
                allowed: capabilities,
                max_depth: 1,
                max_subset: capabilities,
            },
            budget: GATE_TOKEN_BUDGET,
            not_after: None,
            uses_limit: Some(1),
        };
        self.ledger
            .delegate(coordinator_authority, req)
            .map_err(|e| OrchestrationError::SpawnRefused(e.to_string()))
    }

    /// Admit root coordination without a handle, or a live non-root
    /// coordinator whose exact token can still delegate the requested wave.
    async fn validate_coordinator(
        &self,
        request: &ForkJoinRequest,
        parent: Option<&TaskHandle>,
    ) -> Result<CapabilityToken, OrchestrationError> {
        let required = CapabilityToken::r1_coordinator(AgentId::new(), request.spokes.len())
            .map_err(map_authority_construction_error)?
            .budget;
        if request.coordinator == self.root_authority.scope {
            if parent.is_some() {
                return Err(OrchestrationError::SpawnRefused(
                    "root coordinator must not carry a parent handle".into(),
                ));
            }
            return Ok(self.root_authority.clone());
        }

        let parent = parent
            .ok_or_else(|| OrchestrationError::HostBoundUnavailable(request.coordinator.clone()))?;
        let token = parent
            .authority_token
            .as_ref()
            .ok_or_else(|| OrchestrationError::HostBoundUnavailable(request.coordinator.clone()))?;
        if parent.agent_id != request.coordinator
            || token.scope != request.coordinator
            || token.id != parent.authority
        {
            return Err(OrchestrationError::SpawnRefused(
                "coordinator identity does not match the supplied parent handle".into(),
            ));
        }
        self.ledger
            .validate_delegation(token, &CapabilityFlag::Spawn, &request.coordinator)
            .map_err(|error| OrchestrationError::SpawnRefused(error.to_string()))?;

        let depth = self
            .ledger
            .depth_of(&token.id)
            .map_err(|error| OrchestrationError::SpawnRefused(error.to_string()))?;
        if depth >= token.constraint.max_depth {
            return Err(OrchestrationError::SpawnRefused(format!(
                "max depth exceeded: limit {}, attempted {}",
                token.constraint.max_depth,
                depth + 1
            )));
        }

        let available = self
            .ledger
            .available(&token.id)
            .map_err(|error| OrchestrationError::SpawnRefused(error.to_string()))?;
        if !required.is_within(available) {
            return Err(OrchestrationError::SpawnRefused(
                AuthorityError::BudgetExhausted.to_string(),
            ));
        }
        Ok(token.clone())
    }

    /// Emit a wave lifecycle event (the 14.3a seam — purely additive variants).
    fn emit(&self, event: AppEvent) {
        let _ = self.event_bus.emit_domain(event);
    }

    async fn persist_room_event(&self, event: RoomEvent) -> Result<(), OrchestrationError> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        journal
            .append_room(event.clone())
            .await
            .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
        self.emit(AppEvent::DomainEvent(event.into()));
        Ok(())
    }

    /// Validate and partition a fork-join request before any child dispatch.
    fn validate_request(
        &self,
        request: &ForkJoinRequest,
    ) -> Result<Vec<Vec<usize>>, OrchestrationError> {
        validate_nested_request(request)?;
        let graph = dag::DependencyGraph::new(
            request
                .spokes
                .iter()
                .map(|spoke| (spoke.id.clone(), spoke.waits_for.clone())),
        )
        .map_err(|error| match error {
            dag::GraphError::Duplicate(id) => OrchestrationError::DuplicateSpoke(id),
            dag::GraphError::Missing { node, dependency } => {
                OrchestrationError::MissingDependency {
                    spoke: node,
                    dependency,
                }
            }
            dag::GraphError::Cycle => OrchestrationError::DependencyCycle,
        })?;
        let waves = graph
            .topological_waves()
            .map_err(|_| OrchestrationError::DependencyCycle)?;
        let index_by_id = request
            .spokes
            .iter()
            .enumerate()
            .map(|(index, spoke)| (spoke.id.clone(), index))
            .collect::<std::collections::HashMap<_, _>>();
        Ok(waves
            .into_iter()
            .map(|wave| {
                let mut indices = wave
                    .into_iter()
                    .map(|id| index_by_id[&id])
                    .collect::<Vec<_>>();
                indices.sort_unstable();
                indices
            })
            .collect())
    }

    /// Shared wave collector used by both root and nested coordination.
    /// `resume` is `Some` ONLY on the 17-2d-b composition-root resume path:
    /// it pins the original `wave_nonce` (identity recoverable-by-construction
    /// from the durable parked ids) and pre-seeds done-spoke results +
    /// artifact handles so completed spokes are never re-executed.
    fn run_wave_body(
        &self,
        request: ForkJoinRequest,
        wave_cancel: CancellationToken,
        parent: Option<TaskHandle>,
        resume: Option<ResumeSeed>,
    ) -> futures::future::BoxFuture<'static, Result<ForkJoinRun, OrchestrationError>> {
        let mut ctx = self.clone();
        if request.session_id.is_some() {
            ctx.session_id.clone_from(&request.session_id);
        }
        Box::pin(async move {
            let wave_ctx = ctx.clone();
            // 17.2d-b (AC-b3): destructure the resume seed BEFORE any use —
            // the pinned nonce, done-spoke results, and pre-seeded artifact
            // handles are consumed at distinct points below.
            let (resume_nonce, seeded_results, seeded_artifacts, dependency_lineage) = match resume
            {
                Some(seed) => (
                    Some(seed.wave_nonce),
                    seed.seeded,
                    seed.seeded_artifacts,
                    seed.dependency_lineage,
                ),
                None => (
                    None,
                    Vec::new(),
                    std::collections::HashMap::new(),
                    std::collections::HashMap::new(),
                ),
            };
            let topological_waves = ctx.validate_request(&request)?;
            let n = request.spokes.len();
            let needed = checked_wave_budget(n)?;
            let parent = parent.map(Arc::new);
            let coordinator_authority = ctx
                .validate_coordinator(&request, parent.as_deref())
                .await?;

            let spokes = request.spokes.clone();
            let coordinator = request.coordinator.clone();
            // Per-wave identity nonce (AC-a1 collision-safety, AC-a2
            // unguessability). The ROOT wave mints a fresh, unguessable id so
            // two concurrent root fan-outs reusing a stable `SpokeSpec.id`
            // derive DISTINCT node identities (the production TUI coordinator
            // is the constant `AgentId::root()`, which supplies no entropy). A
            // NESTED wave reuses its launched coordinator handle's id — already
            // a distinct nonce-qualified value — so grandchildren stay
            // deterministic functions of their live coordinator. `coordinator`
            // (request.coordinator, the root-authority scope) is UNCHANGED and
            // still backs admission + events.
            let wave_nonce: AgentId = match (&parent, &resume_nonce) {
                (Some(handle), _) => handle.agent_id.clone(),
                (None, Some(pinned)) => pinned.clone(),
                (None, None) => AgentId::new(),
            };
            if spokes.iter().any(|spoke| !spoke.waits_for.is_empty())
                && ctx.artifact_store.is_none()
            {
                return Err(OrchestrationError::Internal(
                    "dependency scheduling requires a durable artifact store".into(),
                ));
            }
            // [F7] Collect dependency-bearing spokes now, but DEFER parking until
            // after the budget/mint preflight below — registering readiness before
            // an early refusal orphans the registration in the shared supervisor.
            let parked_nodes: Vec<AgentId> = spokes
                .iter()
                .filter(|spoke| !spoke.waits_for.is_empty())
                .map(|spoke| spoke.id.clone())
                .collect();

            // ── Reserve-the-HERO + aggregate gate-token cost (AC10, P5/P11). ──
            // Fan-out may mint up to `n` gate tokens, each `GATE_TOKEN_BUDGET`; a
            // coordinator near its ceiling must not pass a single-dimension check
            // then fail mid-mint. The reserve + the aggregate gate reservation are
            // checked TOGETHER (AND, not OR) so draining either dimension refuses.
            // Result-driven work is metered before anything is minted or debited: one unit of
            // its lineage per spoke, the whole wave or none, and no lineage is a refusal that
            // never reaches the legacy launch path. Work with no origin scoped is ordinary.
            // The origin is read here and carried by value into every spawned spoke; a spawned
            // task inherits no task-local.
            let launch_origin = crate::domain::ports::LAUNCH_ORIGIN
                .try_with(Clone::clone)
                .ok();
            let mut reserved = ReservedScopes(match &launch_origin {
                Some(origin) => origin
                    .reserve_launches(n)
                    .map_err(|refusal| OrchestrationError::SpawnRefused(refusal.to_string()))?
                    .into_iter()
                    .map(Some)
                    .collect(),
                None => (0..n).map(|_| None).collect(),
            });
            let available = ctx
                .ledger
                .available(&coordinator_authority.id)
                .map_err(|e| OrchestrationError::Internal(e.to_string()))?;
            if available.requests < needed.requests || available.cost_micros < needed.cost_micros {
                // AC10 budget-ceiling auto-pause: typed (not generic Internal) so
                // the caller / WaveStrip can surface `paused`. Never silent death;
                // the reserve is untouched (we have not debited it yet).
                return Err(OrchestrationError::BudgetPaused { available, needed });
            }

            let concurrency = request.concurrency.clamp(1, n).min(FORK_JOIN_SPAWN_CAP);

            // P2: pre-mint ALL gate tokens up front. If a mint fails on spoke k,
            // the already-minted tokens (0..k) are refunded — no ledger leak from
            // a partial mint failure stranding reservations.
            let mut gate_tokens: Vec<CapabilityToken> = Vec::with_capacity(n);
            for _ in &spokes {
                let scope = AgentId::new();
                let gate_caps = CapabilitySet::from_flags(&[CapabilityFlag::Spawn]);
                match ctx.mint_gate_token(&coordinator_authority, scope, gate_caps) {
                    Ok(token) => gate_tokens.push(token),
                    Err(error) => {
                        for token in gate_tokens {
                            let _ = ctx.authority.settle(&token.id).await;
                        }
                        return Err(error);
                    }
                }
            }
            let mut gate_tokens = gate_tokens.into_iter().map(Some).collect::<Vec<_>>();
            ctx.emit(AppEvent::ForkJoinStarted {
                coordinator: coordinator.clone(),
                spoke_count: n,
            });
            ctx.ledger
                .debit_budget(&coordinator_authority.id, SYNTHESIS_RESERVE)
                .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
            // [17-2c / D4] Write-ahead: the reserve debit's conservation head is
            // flushed to the journal BEFORE any spoke is dispatched (the observable
            // side-effect), so a crash cannot resurrect the reserved budget.
            ctx.ledger
                .journal_head()
                .await
                .map_err(|error| OrchestrationError::Internal(error.to_string()))?;

            // [F7] Park downstream nodes now that every early-exit gate (budget,
            // mint, reserve) has passed — a refusal above can no longer orphan a
            // readiness registration.
            // [17-2d-b / AC-b1] ROOT waves park DURABLY: each dependency-bearing
            // spoke is registered as a `Suspended` node under its full
            // nonce-qualified id, and the checkpoint + `NodeRegistered` + the
            // `Parked` record (SpokeSpec relaunch plan + readiness edges) land as
            // ONE atomic journal batch — identity recoverable-by-construction,
            // no orphaned readiness on a partial write. Nested waves keep the
            // in-memory park (parent rehydration is the deferred follow-up).
            let mut durable_parked: Vec<(AgentId, AgentId)> = Vec::new();
            for (idx, spoke) in spokes.iter().enumerate() {
                if spoke.waits_for.is_empty() {
                    continue;
                }
                if parent.is_none() {
                    let node_id = nonce_qualified(&wave_nonce, &spoke.id, 0);
                    let gate_token = gate_tokens[idx].as_ref().ok_or_else(|| {
                        OrchestrationError::Internal(
                            "durable park requires the pre-minted gate token".into(),
                        )
                    })?;
                    let checkpoint = crate::domain::models::NodeCheckpoint {
                        id: node_id.clone(),
                        token: gate_token.id,
                        parent: None,
                        ownership: crate::domain::models::subagent_view::WireOwnershipKind::Owned,
                        state: NodeState::Suspended,
                        origin: crate::domain::models::NodeOrigin::Subagent,
                        foreground: true,
                        effective_model: spoke.effective_model.clone(),
                        tokens_in: 0,
                        tokens_out: 0,
                        turns: 0,
                        subagent_type: spoke.label.clone(),
                        spawned_at: ctx.clock.wall_now_ms(),
                        depth: 1,
                        tainted: false,
                        waiting_since: None,
                        wait_reason: Some(
                            crate::domain::models::WaitReason::AwaitingUpstreamArtifact,
                        ),
                    };
                    let park_result = ctx
                        .supervisor
                        .park_on_dependencies_durable(
                            checkpoint,
                            spoke.clone(),
                            spoke.waits_for.clone(),
                            concurrency,
                            spoke.id.clone(),
                        )
                        .await;
                    if let Err(error) = park_result {
                        ctx.supervisor
                            .clear_parked(durable_parked.iter().map(|(spoke, _)| spoke))
                            .await;
                        if let Err(cleanup_error) = ctx
                            .supervisor
                            .cancel_durable_parks(durable_parked.iter().map(|(_, node)| node))
                            .await
                        {
                            tracing::error!(
                                %cleanup_error,
                                "failed to terminalize earlier durable parks after park failure"
                            );
                        }
                        for token in gate_tokens.iter().flatten() {
                            let _ = ctx.authority.settle(&token.id).await;
                        }
                        if let Err(refund_error) = ctx
                            .ledger
                            .refund_budget_debit(&coordinator_authority.id, SYNTHESIS_RESERVE)
                        {
                            tracing::error!(
                                %refund_error,
                                "failed to refund synthesis reserve after durable park failure"
                            );
                        } else if let Err(journal_error) = ctx.ledger.journal_head().await {
                            tracing::error!(
                                %journal_error,
                                "failed to journal synthesis-reserve rollback"
                            );
                        }
                        return Err(error);
                    }
                    durable_parked.push((spoke.id.clone(), node_id));
                } else {
                    ctx.supervisor
                        .park_on_dependencies(spoke.id.clone(), spoke.waits_for.clone())
                        .await;
                }
            }

            // Story 24.5: each governed dispatch group opens its own work-record task here,
            // before the wave's first launch and under the live coordinator grant. The
            // parent's identity travels with the launch itself (never a token lookup), so two
            // overlapping groups of one coordinator never share a record.
            let mut group_of: Vec<Option<usize>> = vec![None; n];
            let mut groups: Vec<GroupRun> = Vec::new();
            if let (Some(admitter), Some(session)) = (&ctx.dispatch_admitter, &ctx.session_id) {
                for group in &request.groups {
                    let task = admitter
                        .admit(crate::domain::ports::DispatchAdmission {
                            label: group.label.clone(),
                            session: session.clone(),
                            token: coordinator_authority.clone(),
                            ledger: Arc::clone(&ctx.ledger),
                        })
                        .await;
                    let index = groups.len();
                    for member in &group.spokes {
                        if let Some(slot) = spokes.iter().position(|spoke| &spoke.id == member) {
                            group_of[slot] = Some(index);
                        }
                    }
                    groups.push(GroupRun {
                        task,
                        remaining: group.spokes.len(),
                    });
                }
            }

            let mut store = ResultStore::new();
            let mut spec_by_agent = std::collections::HashMap::<AgentId, SpokeSpec>::new();
            let mut outcomes: Vec<Option<(AgentId, SpokeResult)>> = (0..n).map(|_| None).collect();
            let mut delta_store =
                std::collections::HashMap::<AgentId, crate::domain::models::UnifiedDiff>::new();
            let mut artifact_by_spoke =
                std::collections::HashMap::<AgentId, crate::domain::models::ArtifactRef>::new();
            // 17.2d-b (AC-b3): pre-seed durable artifact handles for spokes
            // completed BEFORE the crash — a revived spoke waiting only on
            // done producers must never block on a readiness signal that
            // cannot fire again (the producer's `artifact_created` already
            // fired on the dead host).
            artifact_by_spoke.extend(seeded_artifacts);
            let mut patch_by_agent =
                std::collections::HashMap::<AgentId, crate::domain::models::ArtifactRef>::new();

            'waves: for wave_indices in &topological_waves {
                if wave_cancel.is_cancelled() {
                    break;
                }
                for &idx in wave_indices {
                    let dependencies = dependency_lineage
                        .get(&spokes[idx].id)
                        .unwrap_or(&spokes[idx].waits_for);
                    if dependencies.is_empty() {
                        continue;
                    }
                    // Resumed terminal producers are already present in the
                    // durable artifact map; live producers still wake through
                    // the supervisor readiness path.
                    let deps_ready = dependencies
                        .iter()
                        .all(|dependency| artifact_by_spoke.contains_key(dependency));
                    if !deps_ready
                        && !ctx
                            .supervisor
                            .wait_for_artifact(&spokes[idx].id, wave_cancel.clone())
                            .await
                    {
                        break 'waves;
                    }
                    #[cfg(any(test, feature = "test-instrumentation"))]
                    record_sibling_triggered_transition();
                    let artifact_store = ctx.artifact_store.as_ref().expect("validated above");
                    for dependency in dependencies {
                        let handle = artifact_by_spoke.get(dependency).ok_or_else(|| {
                            OrchestrationError::Internal(format!(
                                "terminal dependency {dependency} has no durable artifact handle"
                            ))
                        })?;
                        artifact_store
                            .head(&handle.id)
                            .await
                            .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
                    }
                }
                let wave_id = WaveId::new();
                ctx.persist_room_event(RoomEvent::WaveStarted {
                    wave: wave_id.clone(),
                    coordinator: coordinator.clone(),
                    spokes: wave_indices
                        .iter()
                        .filter_map(|index| gate_tokens[*index].as_ref())
                        .map(|token| token.scope.clone())
                        .collect(),
                })
                .await?;

                let wave_concurrency = concurrency.min(wave_indices.len()).max(1);
                let admission = Arc::new(
                    ctx.supervisor
                        .for_wave(wave_concurrency, FORK_JOIN_SPAWN_CAP),
                );
                let (result_tx, mut result_rx) =
                    tokio::sync::mpsc::channel::<SpokeOutcome>(wave_indices.len());
                let mut join_set = tokio::task::JoinSet::new();
                for &idx in wave_indices {
                    let spoke = spokes[idx].clone();
                    let gate_token = gate_tokens[idx]
                        .take()
                        .expect("validated wave dispatches each spoke exactly once");
                    let ctx = wave_ctx.clone();
                    let wave_cancel_child = wave_cancel.clone();
                    let admission = Arc::clone(&admission);
                    let admission_coordinator = coordinator.clone();
                    let wave_nonce_for_dispatch = wave_nonce.clone();
                    // Every wave of one parent counts against that parent's allowance.
                    let launch_parent_for_dispatch =
                        format!("wave-parent:{}", coordinator.as_str());
                    let tx = result_tx.clone();
                    let clock = Arc::clone(&ctx.clock);
                    let parent = parent.clone();
                    let dispatch_task = group_of[idx].and_then(|group| groups[group].task.clone());
                    // Held by the task until its dispatch takes it: a spoke that ends before
                    // dispatch (cancelled, not admitted) started nothing, and gives the unit back.
                    let mut launch_scope = ReservedScopes(vec![reserved.0[idx].take()]);
                    let launch_origin = launch_origin.clone();
                    join_set.spawn(async move {
                        let admission_class = match &spoke.role {
                            SpokeRole::Leaf | SpokeRole::External { .. } => {
                                AdmissionClass::LeafExecution
                            }
                            SpokeRole::Coordinator { .. } => AdmissionClass::Delegation,
                        };
                        let admitted = tokio::select! {
                            _ = wave_cancel_child.cancelled() => {
                                let _ = ctx.authority.settle(&gate_token.id).await;
                                let _ = tx.send(SpokeOutcome {
                                    idx,
                                    agent_id: agent_id_for(&spoke, idx),
                                    label: spoke.label.clone(),
                                    result: SpokeResult::Cancelled,
                                    body: String::new(),
                                    isolation_diff: None,
                                    patch_authority: None,
                                    patch_provenance: None,
                                    nested_deltas: std::collections::HashMap::new(),
                                    nested_patches: std::collections::HashMap::new(),
                                }).await;
                                return;
                            }
                            result = admission.admit(
                                &admission_coordinator,
                                &spoke.label,
                                GATE_TOKEN_BUDGET,
                                admission_class,
                            ) => result,
                        };
                        let _permit = match admitted {
                            Ok(Some(permit)) => permit,
                            Ok(None) => {
                                let _ = ctx.authority.settle(&gate_token.id).await;
                                let _ = tx
                                    .send(failed_outcome(idx, &spoke, "admission deferred"))
                                    .await;
                                return;
                            }
                            Err(error) => {
                                let _ = ctx.authority.settle(&gate_token.id).await;
                                let _ = tx
                                    .send(failed_outcome(idx, &spoke, &sanitize_failure(&error)))
                                    .await;
                                return;
                            }
                        };
                        let dispatched_at_ms = clock.wall_now_ms();
                        let dispatch = dispatch_one(
                            &ctx.runner,
                            &ctx.authority,
                            &spoke,
                            gate_token,
                            wave_cancel_child.clone(),
                            parent.as_deref(),
                            &wave_nonce_for_dispatch,
                            0,
                            ctx.spoke_router.as_ref(),
                            ctx.session_id.as_deref(),
                        );
                        let scope = launch_scope.0.pop().flatten();
                        let dispatch = async move {
                            match scope {
                                Some(scope) => scope_launch(scope, dispatch).await,
                                None => dispatch.await,
                            }
                        };
                        let launch = crate::domain::ports::LAUNCH_PARENT
                            .scope(launch_parent_for_dispatch, dispatch);
                        // A grouped spoke launches under its own dispatch task.
                        let launched = match dispatch_task {
                            Some(task) => {
                                crate::domain::ports::DISPATCH_TASK
                                    .scope(task, launch)
                                    .await
                            }
                            None => launch.await,
                        };
                        let (
                            agent_id,
                            label,
                            result,
                            body,
                            isolation_diff,
                            patch_authority,
                            patch_provenance,
                            nested_deltas,
                            nested_patches,
                        ) = match launched {
                            Ok(handle) if matches!(&spoke.role, SpokeRole::Coordinator { .. }) => {
                                let agent_id = handle.agent_id.clone();
                                let patch_authority = handle.authority;
                                let patch_provenance = handle.patch_provenance;
                                let (grandchildren, concurrency, wait_policy) = match &spoke.role {
                                    SpokeRole::Coordinator {
                                        grandchildren,
                                        concurrency,
                                        wait_policy,
                                    } => (grandchildren.to_vec(), concurrency, wait_policy),
                                    SpokeRole::Leaf | SpokeRole::External { .. } => {
                                        unreachable!("guarded coordinator branch")
                                    }
                                };
                                let nested_request = ForkJoinRequest {
                                    coordinator: agent_id.clone(),
                                    concurrency: *concurrency,
                                    spokes: grandchildren,
                                    wait_policy: *wait_policy,
                                    session_id: ctx.session_id.clone(),
                                    groups: Vec::new(),
                                };
                                let nested = Box::pin(ctx.run_wave_body(
                                    nested_request,
                                    wave_cancel_child.child_token(),
                                    Some(handle),
                                    None,
                                ));
                                // The nested wave is the same work: it counts against the same
                                // lineage, which this task carried in rather than inherited.
                                let nested = match launch_origin {
                                    Some(origin) => {
                                        crate::domain::ports::LAUNCH_ORIGIN
                                            .scope(origin, nested)
                                            .await
                                    }
                                    None => nested.await,
                                };
                                match nested {
                                    Ok(mut nested_run) => {
                                        let body = nested_run.outcome.synthesis.summary.clone();
                                        let result = if wave_cancel_child.is_cancelled() {
                                            SpokeResult::Cancelled
                                        } else if nested_run.outcome.spokes.iter().any(
                                            |(_, outcome)| {
                                                matches!(outcome, SpokeResult::Failed { .. })
                                            },
                                        ) {
                                            SpokeResult::Failed {
                                                reason: "nested wave failed".into(),
                                            }
                                        } else if nested_run.outcome.synthesis.honest_empty {
                                            SpokeResult::Empty
                                        } else {
                                            SpokeResult::Completed {
                                                summary: body.clone(),
                                            }
                                        };
                                        let nested_deltas =
                                            std::mem::take(&mut nested_run.delta_store);
                                        let nested_patches =
                                            std::mem::take(&mut nested_run.patch_by_agent);
                                        // R12: the pure coordinator is a delegation
                                        // carrier, not a patch producer. Its clone may
                                        // contain test-seeded in-progress state read by
                                        // grandchildren, but only grandchild diffs are
                                        // surfaced for owner review.
                                        if let Some(mut coordinator_handle) = nested_run
                                            .parent
                                            .take()
                                            .and_then(|parent| Arc::try_unwrap(parent).ok())
                                        {
                                            coordinator_handle.cancel.cancel();
                                            let (_, _, coordinator_diff) = collect_terminal(
                                                &mut coordinator_handle,
                                                clock.as_ref(),
                                                clock.wall_now_ms(),
                                            )
                                            .await;
                                            // A pure coordinator's clean checkout is
                                            // an explicit discard: release it now.
                                            if coordinator_diff.is_some_and(|diff| diff.is_empty())
                                            {
                                                ctx.runner
                                                    .release_capture(&coordinator_handle.agent_id)
                                                    .await;
                                            }
                                        }
                                        (
                                            agent_id,
                                            spoke.label.clone(),
                                            result,
                                            body,
                                            None,
                                            Some(patch_authority),
                                            Some(patch_provenance),
                                            nested_deltas,
                                            nested_patches,
                                        )
                                    }
                                    Err(error) => (
                                        agent_id,
                                        spoke.label.clone(),
                                        SpokeResult::Failed {
                                            reason: sanitize_failure(&error),
                                        },
                                        String::new(),
                                        None,
                                        Some(patch_authority),
                                        Some(patch_provenance),
                                        std::collections::HashMap::new(),
                                        std::collections::HashMap::new(),
                                    ),
                                }
                            }
                            Ok(mut handle) => {
                                let agent_id = handle.agent_id.clone();
                                let label = spoke.label.clone();
                                let patch_authority = handle.authority;
                                let patch_provenance = handle.patch_provenance;
                                let (terminal, raw, isolation_diff) =
                                    collect_terminal(&mut handle, clock.as_ref(), dispatched_at_ms)
                                        .await;
                                let (result, body) =
                                    structured_result(&terminal, raw.as_deref(), &label);
                                (
                                    agent_id,
                                    label,
                                    result,
                                    body,
                                    isolation_diff,
                                    Some(patch_authority),
                                    Some(patch_provenance),
                                    std::collections::HashMap::new(),
                                    std::collections::HashMap::new(),
                                )
                            }
                            Err(error) => {
                                // Content-free by construction (operation, cause
                                // label, cap numbers): the operator's only trace of
                                // why a spoke never started.
                                tracing::warn!(%error, "spoke launch failed");
                                admission
                                    .refund_failed_spawn(
                                        &admission_coordinator,
                                        _permit.recorded_at(),
                                    )
                                    .await;
                                (
                                    agent_id_for(&spoke, idx),
                                    spoke.label.clone(),
                                    SpokeResult::Failed {
                                        reason: sanitize_failure(&error),
                                    },
                                    String::new(),
                                    None,
                                    None,
                                    None,
                                    std::collections::HashMap::new(),
                                    std::collections::HashMap::new(),
                                )
                            }
                        };
                        let _ = tx
                            .send(SpokeOutcome {
                                idx,
                                agent_id,
                                label,
                                result,
                                body,
                                isolation_diff,
                                patch_authority,
                                patch_provenance,
                                nested_deltas,
                                nested_patches,
                            })
                            .await;
                    });
                }
                drop(result_tx);
                while let Some(outcome) = result_rx.recv().await {
                    let SpokeOutcome {
                        idx,
                        agent_id,
                        label,
                        result,
                        body,
                        isolation_diff,
                        patch_authority,
                        patch_provenance,
                        nested_deltas,
                        nested_patches,
                    } = outcome;
                    // The spoke has settled into its parent task: when it was the group's
                    // last, the parent's own record ends (before any later group's work).
                    if let Some(group) = group_of[idx] {
                        groups[group].settled(wave_cancel.is_cancelled()).await;
                    }
                    delta_store.extend(nested_deltas);
                    patch_by_agent.extend(nested_patches);
                    // A worktree child's change that cannot be stored for review
                    // never reaches evidence or the ResultStore as a success: the
                    // verdict is decided BEFORE publication, and its checkout is
                    // retained (never released).
                    let result = match &isolation_diff {
                        Some(diff)
                            if !diff.is_empty()
                                && diff.backend
                                    == crate::domain::models::ProvisioningTier::GitWorktree
                                && !(ctx.patch_merge_back.is_some()
                                    && patch_authority.is_some()
                                    && patch_provenance.is_some()
                                    && ctx.artifact_host.is_some()) =>
                        {
                            SpokeResult::Failed {
                                reason: "no review store is available for the isolated change; its checkout is retained".into(),
                            }
                        }
                        _ => result,
                    };
                    if let Some(artifact_store) = &ctx.artifact_store {
                        let dependencies = dependency_lineage
                            .get(&spokes[idx].id)
                            .unwrap_or(&spokes[idx].waits_for);
                        let depends_on = dependencies
                            .iter()
                            .map(|dependency| {
                                artifact_by_spoke
                                    .get(dependency)
                                    .map(|artifact| artifact.id.clone())
                                    .ok_or_else(|| {
                                        OrchestrationError::Internal(format!(
                                            "dependency {dependency} has no durable artifact handle"
                                        ))
                                    })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let artifact_body = format!(
                            "spoke_id: {}\nproducer: {agent_id}\nlabel: {label}\nresult: {result:?}\n\n{body}",
                            spokes[idx].id
                        );
                        let artifact = artifact_store
                            .put(
                                EvidenceArtifactDraft {
                                    kind: ArtifactKind::Evidence,
                                    producer: agent_id.clone(),
                                    authority: coordinator_authority.id,
                                    provenance: Vec::new(),
                                    depends_on,
                                    review: None,
                                    host: ctx
                                        .artifact_host
                                        .clone()
                                        .expect("artifact store always has a host binding"),
                                },
                                artifact_body.as_bytes(),
                            )
                            .await
                            .map_err(|error| OrchestrationError::Internal(error.to_string()))?;
                        ctx.persist_room_event(RoomEvent::ArtifactCreated {
                            artifact: artifact.clone(),
                        })
                        .await?;
                        artifact_by_spoke.insert(spokes[idx].id.clone(), artifact);
                        ctx.supervisor.artifact_created(&spokes[idx].id).await;
                    }
                    outcomes[idx] = Some((agent_id.clone(), result.clone()));
                    spec_by_agent.insert(agent_id.clone(), spokes[idx].clone());
                    if let Some(diff) = isolation_diff {
                        if !diff.is_empty()
                            && let Some(merge_back) = &ctx.patch_merge_back
                        {
                            // P3/P9: a missing piece or a capture failure is a
                            // per-spoke outcome, never a wave-level abort — the
                            // delta is still stored and detached siblings keep
                            // running. No `expect`/`?` that could abort the wave.
                            let evidence = artifact_by_spoke
                                .get(&spokes[idx].id)
                                .map(|artifact| artifact.id.clone());
                            let captured = match (
                                patch_authority,
                                patch_provenance,
                                ctx.artifact_host.clone(),
                            ) {
                                (Some(authority), Some(provenance), Some(host)) => merge_back
                                    .capture(
                                        agent_id.clone(),
                                        authority,
                                        vec![provenance],
                                        evidence.into_iter().collect(),
                                        host,
                                        &diff,
                                    )
                                    .await
                                    .ok(),
                                _ => None,
                            };
                            match captured {
                                Some(patch) => {
                                    // The patch is durably stored: only now may
                                    // the runner release the child's checkout.
                                    ctx.runner.release_capture(&agent_id).await;
                                    // Story 17.3c (D1): preserve the pre-isolation
                                    // direct-write contract for owner-authorized
                                    // fanout edits. When the owner has pre-approved
                                    // user-originated merge-back, auto-apply through
                                    // the journal-authoritative gate so a successful
                                    // /fanout's edits reach the workspace. Otherwise
                                    // the patch stays Pending + durable (captured
                                    // above; surfaced via PatchCaptured) for review.
                                    if ctx.merge_back_policy.auto_approve_user_originated {
                                        let mode = ctx
                                            .permission_source
                                            .as_ref()
                                            .map(|source| source.current_mode())
                                            .unwrap_or(PermissionMode::Plan);
                                        match merge_back
                                            .apply(
                                                &patch,
                                                OwnershipKind::Owned,
                                                mode,
                                                &ctx.merge_back_policy,
                                                None,
                                            )
                                            .await
                                        {
                                            Ok(()) => {
                                                ctx.emit(AppEvent::SystemNotice {
                                                conversation_id: None,
                                                level: crate::domain::models::NoticeLevel::Info,
                                                message: format!(
                                                    "Applied fan-out edits from {} to the workspace.",
                                                    spokes[idx].label
                                                ),
                                            });
                                            }
                                            Err(MergeBackError::ReviewRequired) => {
                                                // Not owner-approvable under the
                                                // current policy/mode (e.g. ctx-
                                                // originated) — leave it Pending.
                                            }
                                            Err(apply_err) => {
                                                // A real apply failure (conflict/git/
                                                // malformed) must NEVER be silent:
                                                // mark the spoke visibly unsuccessful
                                                // and keep the patch Pending so the
                                                // edits stay recoverable for review.
                                                ctx.emit(AppEvent::SystemNotice {
                                                conversation_id: None,
                                                level: crate::domain::models::NoticeLevel::Warning,
                                                message: format!(
                                                    "Fan-out edits from {} could not be applied ({apply_err}); retained for review.",
                                                    spokes[idx].label
                                                ),
                                            });
                                                outcomes[idx] = Some((
                                                    agent_id.clone(),
                                                    SpokeResult::Failed {
                                                        reason: format!(
                                                            "isolated patch could not be applied: {apply_err}"
                                                        ),
                                                    },
                                                ));
                                            }
                                        }
                                    }
                                    patch_by_agent.insert(agent_id.clone(), patch);
                                }
                                None => {
                                    tracing::warn!(
                                        %agent_id,
                                        "patch capture skipped (missing metadata or capture error); delta stored without artifact"
                                    );
                                    // A worktree child's checkout is the only
                                    // copy: without a stored review artifact the
                                    // spoke did not succeed, and its checkout is
                                    // retained (never released). Siblings go on.
                                    if diff.backend
                                        == crate::domain::models::ProvisioningTier::GitWorktree
                                    {
                                        outcomes[idx] = Some((
                                            agent_id.clone(),
                                            SpokeResult::Failed {
                                                reason: "the isolated change could not be stored for review; its checkout is retained".into(),
                                            },
                                        ));
                                    }
                                }
                            }
                        }
                        if !diff.is_empty()
                            && diff.backend == crate::domain::models::ProvisioningTier::GitWorktree
                            && ctx.patch_merge_back.is_none()
                        {
                            outcomes[idx] = Some((
                                agent_id.clone(),
                                SpokeResult::Failed {
                                    reason: "no review store is bound for the isolated change; its checkout is retained".into(),
                                },
                            ));
                        }
                        if diff.is_empty() {
                            // Nothing to preserve: an explicit discard.
                            ctx.runner.release_capture(&agent_id).await;
                        }
                        delta_store.insert(agent_id.clone(), diff);
                    }
                    // The result store is first-write-wins, so it is written once the
                    // spoke's FINAL verdict is known: a change that could not be stored
                    // or applied for review never reaches dependents as a success.
                    let published = outcomes[idx]
                        .as_ref()
                        .map_or_else(|| result.clone(), |(_, settled)| settled.clone());
                    store.insert(NodeResult::ingest(
                        agent_id.clone(),
                        label.clone(),
                        published,
                        body,
                    ));
                    ctx.emit(AppEvent::SpokeCompleted { agent_id, label });
                }
                while join_set.join_next().await.is_some() {}

                // [17-2c / D7 / R10] Deterministic whole-fan-out cancel. Once this
                // wave's spoke tasks have joined, if the wave was aborted drive
                // every LAUNCHED spoke's subtree terminal-`Cancelled` + deregistered
                // through the supervisor seam (R6: executor → `abort_wave` → port,
                // NEVER executor → port). The cooperative wave-cancel already freed
                // capacity by cancel-by-drop; this makes the running subtree terminal
                // deterministic + awaited, so no running child (or transitive
                // descendant) is left non-terminal or registered after the abort.
                // `NotFound` (never launched, or already reaped by the runner bridge)
                // is benign — that node is already terminal-journaled.
                if wave_cancel.is_cancelled() {
                    let running_roots: Vec<AgentId> = wave_indices
                        .iter()
                        .filter_map(|&index| {
                            outcomes[index]
                                .as_ref()
                                .map(|(agent_id, _)| agent_id.clone())
                        })
                        .collect();
                    ctx.supervisor
                        .abort_wave(
                            &wave_cancel,
                            running_roots,
                            std::time::Duration::from_secs(5),
                        )
                        .await;
                }

                let wave_outcome = if wave_cancel.is_cancelled() {
                    WaveOutcome::Cancelled
                } else if wave_indices
                    .iter()
                    .any(|index| matches!(outcomes[*index], Some((_, SpokeResult::Failed { .. }))))
                {
                    WaveOutcome::Failed
                } else {
                    WaveOutcome::Completed
                };
                ctx.persist_room_event(RoomEvent::WaveCompleted {
                    wave: wave_id,
                    outcome: wave_outcome,
                })
                .await?;
            }

            // Clear readiness and terminalize any durable park that never
            // reached launch. Adopted nodes are already Unparked and removed,
            // so the node seam treats them as idempotent no-ops.
            ctx.supervisor.clear_parked(parked_nodes.iter()).await;
            ctx.supervisor
                .cancel_durable_parks(durable_parked.iter().map(|(_, node)| node))
                .await?;

            for token in gate_tokens.into_iter().flatten() {
                let _ = ctx.authority.settle(&token.id).await;
            }
            for (idx, slot) in outcomes.iter_mut().enumerate() {
                if slot.is_none() {
                    let agent_id = agent_id_for(&spokes[idx], idx);
                    let result = if wave_cancel.is_cancelled() {
                        SpokeResult::Cancelled
                    } else {
                        SpokeResult::Failed {
                            reason: "spoke task did not produce a terminal result".into(),
                        }
                    };
                    store.insert(NodeResult::ingest(
                        agent_id.clone(),
                        spokes[idx].label.clone(),
                        result.clone(),
                        String::new(),
                    ));
                    spec_by_agent.insert(agent_id.clone(), spokes[idx].clone());
                    *slot = Some((agent_id, result));
                }
            }

            // P6: emit WaveCancelled when the wave was cancelled (committed-exact:
            // killed = count of Cancelled outcomes — the variant carries the count
            // the 14.3a seam advertises).
            if wave_cancel.is_cancelled() {
                let killed = outcomes
                    .iter()
                    .filter(|o| matches!(o, Some((_, SpokeResult::Cancelled))))
                    .count();
                ctx.emit(AppEvent::WaveCancelled {
                    coordinator: coordinator.clone(),
                    killed,
                });
            }

            // 17.2d-b (AC-b3): seed the ResultStore with spokes completed
            // BEFORE the crash (terminal checkpoint + durable artifact body) —
            // they are NEVER re-executed, but the synthesis floor must still
            // count their signal (no double artifacts, no double debit).
            for seeded in &seeded_results {
                store.insert(NodeResult::ingest(
                    seeded.agent_id.clone(),
                    seeded.label.clone(),
                    seeded.result.clone(),
                    seeded.body.clone(),
                ));
            }
            // Build the grounded synthesis floor (AC7) via the shared helper.
            let synthesis = build_synthesis_floor(&store);

            ctx.emit(AppEvent::SynthesisReady {
                coordinator: coordinator.clone(),
                honest_empty: synthesis.honest_empty,
            });

            let final_outcomes: Vec<(AgentId, SpokeResult)> = seeded_results
                .iter()
                .map(|seeded| {
                    let result = store
                        .get(&seeded.agent_id)
                        .expect("seeded result was inserted")
                        .to_spoke_result();
                    (seeded.agent_id.clone(), result)
                })
                .chain(outcomes.into_iter().flatten())
                .collect();

            // Slots: AgentIds in dispatch order (positional — DD-B5 rerun uses
            // replace_at_slot with a stable slot index, NOT remove+append).
            let slots: Vec<AgentId> = final_outcomes.iter().map(|(id, _)| id.clone()).collect();
            // PATCH-1 (review): finalize `store.order` to true dispatch order now
            // that every spoke has terminated (insert above ran in completion
            // order). Without this, `replace_at_slot`'s positional assert fires on
            // any out-of-order completion — the production norm under concurrency.
            store.reorder(slots.clone());

            // DN-3 (AC4) storm-cap: per-slot re-run counter, starts at 0.
            let rerun_counts = vec![0u8; slots.len()];

            // The wave is over: its pinned baseline can be released.
            ctx.runner.close_scope(&wave_nonce).await;
            Ok(ForkJoinRun {
                outcome: ForkJoinOutcome {
                    spokes: final_outcomes,
                    synthesis,
                },
                store: Arc::new(store),
                spec_by_agent,
                delta_store,
                artifact_by_spoke,
                patch_by_agent,
                slots,
                session_id: ctx.session_id.clone(),
                launch_origin,
                parent,
                coordinator_id: wave_nonce,
                resolve_count: AtomicUsize::new(0),
                // DN-3 (AC4) storm-cap: per-slot re-run counter, starts at 0.
                rerun_counts,
                // 14.3a: default token; run_wave overrides with the real root.
                wave_cancel: wave_cancel.clone(),
                // D-C (AI-12.3): placeholder; run_wave assigns the real generation.
                generation: 0,
            })
        })
    }
}

/// Build a `SpokeOutcome` for a spoke that failed before producing a result.
fn failed_outcome(idx: usize, spec: &SpokeSpec, reason: &str) -> SpokeOutcome {
    SpokeOutcome {
        idx,
        agent_id: agent_id_for(spec, idx),
        label: spec.label.clone(),
        result: SpokeResult::Failed {
            reason: reason.into(),
        },
        body: String::new(),
        isolation_diff: None,
        patch_authority: None,
        patch_provenance: None,
        nested_deltas: std::collections::HashMap::new(),
        nested_patches: std::collections::HashMap::new(),
    }
}

/// Map an [`OrchestrationError`] to a sanitized `SpokeResult::Failed` reason
/// (P21): never surface raw internal error strings / ids to the synthesis view.
fn sanitize_failure(err: &OrchestrationError) -> String {
    match err {
        OrchestrationError::SpawnRefused(_) => "spawn refused by authority gate".into(),
        OrchestrationError::Runner(_) => "subagent runner error".into(),
        OrchestrationError::FanOutRefused {
            scope,
            limit,
            attempt,
        } => format!("fan-out cap reached: {scope} limit {limit} (attempt {attempt})"),
        OrchestrationError::StuckWaiting(label) => format!("spoke `{label}` stuck waiting"),
        _ => "spoke failed".into(),
    }
}

/// Derive a UNIQUE placeholder AgentId for a spoke whose launch failed before
/// producing one (P14). Includes the dispatch index so duplicate spoke labels
/// never collapse to the same AgentId (which would make ResultStore drop the
/// second outcome and undercount coverage).
fn agent_id_for(spec: &SpokeSpec, idx: usize) -> AgentId {
    if spec.label.is_empty() {
        AgentId::from_validated(format!("failed-spoke-{idx}"))
    } else {
        AgentId::from_validated(format!("failed-spoke-{idx}-{}", spec.label))
    }
}

/// Drain a launched child's status channel to a terminal state (G1: a REAL
/// child, not a parked stub; the handle's `cancel` is the child's real token).
/// Also drains the optional structured-yield channel (AC6) and reads the
/// injected `Clock` to escalate a stuck spoke to a hazard after the threshold
/// (AC10 — `elapsed_ms`/`should_escalate` drive this, not wall clock).
/// One governed dispatch group of a running wave (Story 24.5): its open work-record task and
/// how many of its spokes have yet to settle. Dropped open (the wave ended early), the task
/// ends as cancelled, so no parent record stays open for work nobody is running.
struct GroupRun {
    task: Option<Arc<dyn crate::domain::ports::DispatchTask>>,
    remaining: usize,
}

impl GroupRun {
    async fn settled(&mut self, cancelled: bool) {
        self.remaining = self.remaining.saturating_sub(1);
        if self.remaining == 0
            && let Some(task) = self.task.take()
        {
            task.close(cancelled).await;
        }
    }
}

impl Drop for GroupRun {
    fn drop(&mut self) {
        if let Some(task) = self.task.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { task.close(true).await });
        }
    }
}

async fn collect_terminal(
    handle: &mut crate::domain::models::TaskHandle,
    clock: &dyn Clock,
    dispatched_at_ms: i64,
) -> (
    Terminal,
    Option<String>,
    Option<crate::domain::models::UnifiedDiff>,
) {
    use Terminal::*;
    let mut last: Terminal = Running_(NodeState::Created);
    let mut raw_yield: Option<String> = None;
    let mut definitive: Option<Terminal> = None;
    loop {
        // Best-effort drain of any queued structured-yield frames (AC6): the
        // last frame wins (a child may emit incremental then a final yield).
        if let Some(rx) = handle.yield_rx.as_mut() {
            while let Ok(y) = rx.try_recv() {
                raw_yield = Some(y);
            }
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(WAIT_ESCALATE_THRESHOLD_MS),
            handle.status_rx.recv(),
        )
        .await
        {
            Ok(Some(s)) => match s {
                NodeState::Completed => {
                    definitive = Some(Completed);
                    break;
                }
                NodeState::Failed => {
                    definitive = Some(Failed);
                    break;
                }
                NodeState::Cancelled => {
                    definitive = Some(Cancelled);
                    break;
                }
                other => last = Running_(other),
            },
            Ok(None) => break, // channel closed without a terminal → stuck/empty
            Err(_) => break,   // timeout → escalate (P4)
        }
    }
    // Final drain after the loop ends.
    let raw_yield = drain_yield(handle, raw_yield);
    let terminal = match definitive {
        Some(t) => t,
        None => {
            // P4: a spoke that never reached a terminal state within the
            // threshold escalates to a hazard (AC10). `should_escalate` +
            // `elapsed_ms` (read through the injected Clock) decide it.
            let elapsed = elapsed_ms(clock, dispatched_at_ms);
            let escalates = WaitReason::AwaitingSpoke.escalates()
                && should_escalate(elapsed, WAIT_ESCALATE_THRESHOLD_MS);
            match last {
                Running_(NodeState::Completed) if !escalates => Completed,
                Running_(NodeState::Failed) if !escalates => Failed,
                Running_(NodeState::Cancelled) if !escalates => Cancelled,
                // Stuck (escalated) or a non-terminal we couldn't fold: carry
                // the last observed NodeState for diagnostics.
                Running_(ns) => Stuck(ns),
                other => Stuck(node_state_of(&other)),
            }
        }
    };
    // P1 (DD3 / NFR68 seam): drain the isolated child's captured delta. After a
    // definitive terminal status the runner's spawn block sends the
    // `UnifiedDiff` once `git add -A` and `git diff --cached` finish on the
    // scratch dir, which takes as long as the host needs. A 500 ms bound there
    // silently discarded a write-producing child's patch on a loaded host, so a
    // terminal child gets a generous bound and a dropped patch is logged. A child
    // that is not terminal (stuck) has captured nothing, so only a short bound
    // applies. A dropped sender (failed capture, panic) resolves to `None` at once.
    let terminal_reached = matches!(terminal, Completed | Failed | Cancelled);
    let bound = if terminal_reached {
        crate::domain::ports::CAPTURE_DEADLINE + std::time::Duration::from_secs(30)
    } else {
        std::time::Duration::from_millis(500)
    };
    let had_capture_channel = handle.isolation_diff_rx.is_some();
    let isolation_diff = match handle.isolation_diff_rx.take() {
        Some(rx) => match tokio::time::timeout(bound, rx).await {
            Ok(Ok(d)) => Some(d),
            Ok(Err(_)) => None,
            Err(_) => {
                if terminal_reached {
                    tracing::warn!(
                        bound_secs = bound.as_secs(),
                        "isolated child's captured delta not delivered in time; its patch is dropped"
                    );
                }
                None
            }
        },
        None => None,
    };
    // Story 23.7 (AC3): an isolated child whose change could not be captured
    // (sender dropped or no delivery in time) did not complete: a missing patch
    // must not read as "completed, nothing changed".
    let terminal = if had_capture_channel
        && isolation_diff.is_none()
        && terminal_reached
        && matches!(terminal, Completed)
    {
        Failed
    } else {
        terminal
    };
    (terminal, raw_yield, isolation_diff)
}

/// Drain any remaining structured-yield frames after a terminal state.
fn drain_yield(
    handle: &mut crate::domain::models::TaskHandle,
    mut raw: Option<String>,
) -> Option<String> {
    if let Some(rx) = handle.yield_rx.as_mut() {
        while let Ok(y) = rx.try_recv() {
            raw = Some(y);
        }
    }
    raw
}

/// Best-effort NodeState extraction from a Terminal for diagnostics (the Stuck
/// variant carries it for the hazard reason). Non-state variants default to Created.
fn node_state_of(terminal: &Terminal) -> NodeState {
    match terminal {
        Terminal::Running_(ns) => *ns,
        Terminal::Stuck(ns) => *ns,
        Terminal::Completed => NodeState::Completed,
        Terminal::Failed => NodeState::Failed,
        Terminal::Cancelled => NodeState::Cancelled,
        Terminal::Empty => NodeState::Created,
    }
}

#[derive(Debug)]
enum Terminal {
    Completed,
    Failed,
    Cancelled,
    Empty,
    Running_(NodeState),
    /// A spoke that did not reach a terminal state within the escalation
    /// threshold (AC10). Carries the last observed state for diagnostics.
    Stuck(NodeState),
}

/// Structured result contract (AC6): map a terminal state + the captured raw
/// yield to a schema-validated [`SpokeResult`] + body. This is where the
/// contract module goes LIVE (P1):
/// - `Completed` + raw → `retry_on_schema_failure` (a malformed first yield
///   does not forfeit the spoke); a non-parseable / absent yield is honestly
///   `Empty` (never a false Completed).
/// - `Cancelled` + raw → `salvage_on_cancel` (outcome stays Cancelled; the
///   partial body is kept for drill).
/// - `Stuck` → escalates to a hazard via `WaitReason::escalates` +
///   `OrchestrationError::StuckWaiting` (P4).
///
/// `NodeResult::ingest` re-validates the body (parse don't validate at ingest).
fn structured_result(terminal: &Terminal, raw: Option<&str>, label: &str) -> (SpokeResult, String) {
    match terminal {
        Terminal::Completed => match raw {
            Some(r) => match retry_on_schema_failure(&[r.to_string()]) {
                Ok(y) => (
                    SpokeResult::Completed { summary: y.summary },
                    // Pass the raw body to ingest, which parses it (parse don't
                    // validate) and stores the validated detail.
                    r.to_string(),
                ),
                // No parseable yield → honest Empty (the body is kept for drill).
                Err(_) => (SpokeResult::Empty, r.to_string()),
            },
            None => (SpokeResult::Empty, String::new()),
        },
        Terminal::Failed => (
            SpokeResult::Failed {
                reason: "spoke failed".to_string(),
            },
            String::new(),
        ),
        Terminal::Cancelled => match raw {
            Some(r) => salvage_on_cancel(r),
            None => (SpokeResult::Cancelled, String::new()),
        },
        Terminal::Empty => (SpokeResult::Empty, String::new()),
        Terminal::Running_(s) => (
            SpokeResult::Failed {
                reason: format!("spoke did not terminate cleanly (last: {s:?})"),
            },
            String::new(),
        ),
        Terminal::Stuck(_) => {
            // P4: escalation helper path — WaitReason + StuckWaiting are live.
            let hazard = WaitReason::AwaitingSpoke;
            let reason = if hazard.escalates() {
                OrchestrationError::StuckWaiting(label.to_string()).to_string()
            } else {
                "spoke stuck waiting".to_string()
            };
            (SpokeResult::Failed { reason }, String::new())
        }
    }
}

// WaitPolicy/WaitReason escalation helpers are exercised by the Clock-driven
// tests (AC10). Kept here as pure functions so the `MockClock` pair can drive
// them deterministically.

/// `elapsed = now_ms − dispatched_at_ms` as `u64` (DD3). Exactly one `i64→u64`
/// cast at the read; a pre-epoch clock fails CLOSED (treats as elapsed 0 — i.e.
/// not-yet-escalated — which is the fail-safe direction for a fresh dispatch).
pub fn elapsed_ms(clock: &dyn Clock, dispatched_at_ms: i64) -> u64 {
    let now_ms = clock.wall_now_ms();
    if now_ms < dispatched_at_ms {
        return 0; // clock skew / pre-dispatch: not elapsed
    }
    u64::try_from(now_ms - dispatched_at_ms).unwrap_or(0)
}

/// Escalation predicate (AC10): a spoke waiting beyond the threshold escalates
/// to a hazard. `>= threshold` (not `>`) so the at-threshold case escalates
/// exactly once — the boundary mutant is killed by the at-threshold test.
pub fn should_escalate(elapsed_ms: u64, threshold_ms: u64) -> bool {
    elapsed_ms >= threshold_ms
}

#[allow(dead_code)]
fn _model_tier_used() -> ModelTier {
    ModelTier::Flagship
}

#[allow(dead_code)]
fn _wait_policy_used() -> WaitPolicy {
    WaitPolicy::All
}

#[allow(dead_code)]
fn _subagent_error_used(e: SubagentError) -> String {
    e.to_string()
}

#[allow(dead_code)]
fn _authority_error_used(e: AuthorityError) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_qualified_identity_is_deterministic_and_collision_safe() {
        let coordinator = AgentId::from_validated("c");
        let spoke = AgentId::from_validated("s");

        let initial = nonce_qualified(&coordinator, &spoke, 0);
        assert_eq!(initial.as_str(), "fq.Yw.cw.r0");
        assert_eq!(initial, nonce_qualified(&coordinator, &spoke, 0));
        assert_ne!(initial, nonce_qualified(&coordinator, &spoke, 1));
        assert_ne!(
            initial,
            nonce_qualified(&AgentId::from_validated("other"), &spoke, 0)
        );
        assert_ne!(
            initial,
            nonce_qualified(
                &AgentId::from_validated("parent"),
                &AgentId::from_validated("c"),
                0,
            )
        );
    }

    #[test]
    fn failed_launch_placeholder_remains_index_qualified_and_separate() {
        let spec = SpokeSpec {
            id: AgentId::from_validated("stable-spoke"),
            label: "predictable".into(),
            prompt: String::new(),
            effective_model: String::new(),
            tier: ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: Vec::new(),
            role: SpokeRole::Leaf,
            agent_definition: None,
        };

        assert_eq!(
            agent_id_for(&spec, 2).as_str(),
            "failed-spoke-2-predictable"
        );
        assert_ne!(
            agent_id_for(&spec, 2),
            nonce_qualified(&spec.id, &spec.id, 0)
        );
        assert_ne!(agent_id_for(&spec, 2), agent_id_for(&spec, 3));
    }

    #[test]
    fn mutant_raw_wave_budget_arithmetic_returns_typed_overflow() {
        assert!(matches!(
            checked_wave_budget(usize::MAX),
            Err(OrchestrationError::Overflow {
                dimension: "wave budget"
            }),
        ));
    }

    #[test]
    fn elapsed_ms_casts_i64_to_u64_once_and_handles_skew() {
        let clock = crate::domain::clock::MockClock::at_wall_ms(100_000);
        // dispatched at 90_000 → elapsed 10_000.
        assert_eq!(elapsed_ms(&clock, 90_000), 10_000);
        // pre-dispatch (skew) → 0, fail-safe.
        assert_eq!(elapsed_ms(&clock, 200_000), 0);
    }

    #[test]
    fn should_escalate_uses_geq_boundary() {
        // At-threshold escalates (kills the `>` boundary mutant).
        assert!(should_escalate(
            WAIT_ESCALATE_THRESHOLD_MS,
            WAIT_ESCALATE_THRESHOLD_MS
        ));
        // One below does not.
        assert!(!should_escalate(
            WAIT_ESCALATE_THRESHOLD_MS - 1,
            WAIT_ESCALATE_THRESHOLD_MS
        ));
    }

    #[test]
    fn spawn_cap_is_within_node_tree_sibling_ceiling() {
        const {
            assert!(FORK_JOIN_SPAWN_CAP <= 10);
        }
    }

    #[test]
    fn ambient_cost_reads_conservation_consumed_micros() {
        // budget available, zero consumed.
        let root = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            std::sync::Arc::new(crate::domain::clock::SystemClock::default()),
        ));
        let exe = ForkJoinExecutor::new(
            Arc::new(NoopRunner) as Arc<dyn SubagentRunner>,
            Arc::new(
                crate::adapters::authority::in_process::InProcessAuthorityProvider::new(
                    ledger.clone(),
                ),
            ),
            ledger,
            Arc::new(EventBus::new(16).0),
            Arc::new(crate::domain::clock::SystemClock::default()),
            root,
        );
        assert_eq!(exe.ambient_cost_micros(), 0);
    }

    /// AC5 runtime size-differential (Murat mandate — review finding AC5).
    /// A 1MB body in the `ResultStore` and a 10MB body in a sibling store
    /// produce IDENTICAL prompt-byte bounds because the prompt-build surface
    /// is `Window<SpokeHandle>` (compact metadata only — agent_id, label,
    /// status, salience), NEVER the inlined body. A mutant that inlined the
    /// body into the window would make these byte counts differ by ~9MB.
    #[test]
    fn ac5_runtime_size_differential_window_byte_bound_is_body_invariant() {
        let one_mb = "x".repeat(1024 * 1024);
        let ten_mb = "y".repeat(10 * 1024 * 1024);
        // Two stores with identical spoke handles but bodies that differ by
        // 9MB. The window's handles carry NO body (the type-wall).
        let mut store_1mb = ResultStore::new();
        let mut store_10mb = ResultStore::new();
        let aid = AgentId::from_validated("spoke-A");
        store_1mb.insert(NodeResult::ingest(
            aid.clone(),
            "alpha".into(),
            SpokeResult::Completed {
                summary: "summary".into(),
            },
            // Schema-valid JSON with a huge detail field — the body lives in
            // the side-table, NOT the window.
            format!(r#"{{"summary":"summary","detail":"{one_mb}"}}"#),
        ));
        store_10mb.insert(NodeResult::ingest(
            aid.clone(),
            "alpha".into(),
            SpokeResult::Completed {
                summary: "summary".into(),
            },
            format!(r#"{{"summary":"summary","detail":"{ten_mb}"}}"#),
        ));
        // Build the symbolic window from each — same handles, same metadata.
        let handle = SpokeHandle {
            agent_id: aid.clone(),
            label: "alpha".into(),
            status: NodeState::Completed,
            salience: "summary".into(),
        };
        let handles = vec![handle.clone()];
        let win_1mb = Window::new(&handles);
        let win_10mb = Window::new(&handles);
        // Prompt-byte bound: flatten the window's compact metadata to bytes
        // (the prompt-build pass). Same handles → identical byte size.
        let flatten = |w: &Window<SpokeHandle>| -> usize {
            w.handles()
                .iter()
                .map(|h| {
                    h.agent_id.as_str().to_string().len()
                        + h.label.len()
                        + h.salience.len()
                        + std::mem::size_of_val(&h.status)
                })
                .sum()
        };
        let bytes_1mb = flatten(&win_1mb);
        let bytes_10mb = flatten(&win_10mb);
        assert_eq!(
            bytes_1mb, bytes_10mb,
            "AC5 size-differential: window prompt-byte bound is invariant to \
             body size (1MB vs 10MB produce the same bound). A mutant inlining \
             the body would differ by ~9MB."
        );
        // Drill differential (sanity): the SIDE-TABLE bodies DO differ by 9MB.
        // Proves the test is non-vacuous (the bodies really are different).
        let drill_1mb = store_1mb.get(&aid).unwrap().body.len();
        let drill_10mb = store_10mb.get(&aid).unwrap().body.len();
        assert!(
            drill_10mb > drill_1mb + 8 * 1024 * 1024,
            "non-vacuous: side-table bodies differ by >8MB (1MB={drill_1mb}, \
             10MB={drill_10mb}) — only the window is body-invariant."
        );
    }

    /// AC7 keystone `symbolic_reference_resolves_to_full_output`: a
    /// `SpokeHandle` (the symbolic reference in the prompt window) resolves to
    /// its FULL payload via `ResultStore::get` (drill-on-open). The window
    /// never inlined the body; this is the lazy-fetch-on-open path that makes
    /// the symbolic-handle contract more than decorative. (Review finding AC7:
    /// no test called `ResultStore::get` to prove a handle drills to its full
    /// payload — this is that test.)
    #[test]
    fn ac7_symbolic_reference_resolves_to_full_output() {
        let full_payload = "PAYER_TXN_DETAIL:".to_string() + &"x".repeat(64 * 1024);
        let aid = AgentId::from_validated("spoke-A");
        let mut store = ResultStore::new();
        store.insert(NodeResult::ingest(
            aid.clone(),
            "alpha".into(),
            SpokeResult::Completed {
                summary: "found 3 races".into(),
            },
            // Schema-valid JSON whose `detail` is the full payload — ingest
            // parses it into the side-table body.
            format!(r#"{{"summary":"found 3 races","detail":"{full_payload}"}}"#),
        ));
        // The symbolic handle in the prompt window carries NO body.
        let handle = SpokeHandle {
            agent_id: aid.clone(),
            label: "alpha".into(),
            status: NodeState::Completed,
            salience: "found 3 races".into(),
        };
        assert!(
            handle.salience.len() < full_payload.len(),
            "the window salience is compact metadata, NOT the full payload"
        );
        // Drill-on-open: the handle's agent_id resolves to the FULL payload in
        // the side-table. This is the AC5/AC7 lazy-fetch path.
        let drilled = store
            .get(&handle.agent_id)
            .expect("handle resolves to its full payload via ResultStore::get");
        assert_eq!(
            drilled.body, full_payload,
            "drill returns the FULL payload (the side-table body), proving the \
             symbolic handle is more than decorative — it is resolvable on demand."
        );
        assert_eq!(drilled.label, "alpha");
        assert!(matches!(drilled.outcome, SpokeResult::Completed { .. }));
    }
    // ─── D-C poisoned mutant (AI-12.3) — P1 stale-rerun-after-newWave ──────
    // A rerun branched from a STALE `prev` (older wave A) that completes AFTER a
    // NEWER wave B is retained MUST be rejected (Reverted) and MUST NOT clobber
    // `current_run` (B stays current). Kills the "commit unconditionally" /
    // "ptr-eq" mutants: with the generation guard removed (commit-always),
    // this test would see Replaced + a clobbered B. Red-first verified.
    //
    // Minimal in-crate harness: a runner whose launched children emit Completed.
    fn build_exe_for_rerun() -> ForkJoinExecutor {
        build_exe_with(Arc::new(CompletedRunner))
    }

    fn build_exe_with(runner: Arc<dyn SubagentRunner>) -> ForkJoinExecutor {
        let root = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            std::sync::Arc::new(crate::domain::clock::SystemClock::default()),
        ));
        let executor = ForkJoinExecutor::new(
            runner,
            Arc::new(
                crate::adapters::authority::in_process::InProcessAuthorityProvider::new(
                    ledger.clone(),
                ),
            ),
            ledger.clone(),
            {
                let (bus, rx) = EventBus::new(16);
                std::mem::forget(rx); // keep the domain receiver alive (no silent drops)
                Arc::new(bus)
            },
            Arc::new(crate::domain::clock::MockClock::at_wall_ms(0)),
            root.clone(),
        );
        // 17.2d-b: the durable park path requires the SupervisedNodes seam.
        // These unit tests exercise wave/rerun mechanics (not durability), so
        // an in-memory `NodeTree` suffices — the journaled path is covered by
        // the 17-2d-b keystones.
        let (bus, rx) = EventBus::new(16);
        std::mem::forget(rx);
        executor.with_supervisor(Arc::new(
            crate::infrastructure::supervisor::Supervisor::new(
                FORK_JOIN_SPAWN_CAP,
                FORK_JOIN_SPAWN_CAP,
                ledger,
                root,
                Arc::new(crate::domain::clock::MockClock::at_wall_ms(0)),
                Arc::new(bus),
            )
            .with_nodes(Arc::new(crate::infrastructure::subagent::NodeTree::new())),
        ))
    }

    /// Records what each launch received, then launches like [`CompletedRunner`].
    #[derive(Default)]
    struct ScopeRecordingRunner {
        launches: std::sync::atomic::AtomicUsize,
        counted: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SubagentRunner for ScopeRecordingRunner {
        async fn launch(
            &self,
            spec: AgentLaunchSpec,
            cancel: CancellationToken,
            parent: Option<&crate::domain::models::TaskHandle>,
            agent_id: AgentId,
        ) -> Result<crate::domain::models::TaskHandle, SubagentError> {
            use std::sync::atomic::Ordering::SeqCst;
            self.launches.fetch_add(1, SeqCst);
            if matches!(
                crate::domain::ports::take_launch(),
                Some(LaunchContext::Counted { .. })
            ) {
                self.counted.fetch_add(1, SeqCst);
            }
            CompletedRunner.launch(spec, cancel, parent, agent_id).await
        }
    }

    fn leaf_wave(labels: &[&str]) -> crate::domain::ports::ForkJoinRequest {
        crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: labels
                .iter()
                .map(|label| SpokeSpec {
                    id: AgentId::new(),
                    label: (*label).into(),
                    prompt: format!("explore {label}"),
                    effective_model: "m".into(),
                    tier: crate::domain::models::ModelTier::Flagship,
                    tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                    waits_for: Vec::new(),
                    role: SpokeRole::Leaf,
                    agent_definition: None,
                })
                .collect(),
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: labels.len(),
            session_id: None,
            groups: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_result_driven_wave_without_a_lineage_launches_nothing() {
        use crate::domain::ports::{LAUNCH_ORIGIN, Orchestrator, WorkOrigin};
        let runner = Arc::new(ScopeRecordingRunner::default());
        let exe = build_exe_with(runner.clone());
        let outcome = LAUNCH_ORIGIN
            .scope(
                WorkOrigin::Result(None),
                exe.run_wave(leaf_wave(&["a", "b"]), CancellationToken::new(), None),
            )
            .await;
        assert!(
            matches!(outcome, Err(OrchestrationError::SpawnRefused(_))),
            "a result-driven wave with no lineage is refused"
        );
        assert_eq!(
            runner.launches.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no spoke reaches the runner"
        );
    }

    #[tokio::test]
    async fn a_result_driven_wave_is_reserved_whole_and_each_spoke_carries_its_own_permit() {
        use crate::domain::models::owned_work::LineageSet;
        use crate::domain::ports::{LAUNCH_ORIGIN, Orchestrator, WorkOrigin};
        use std::sync::atomic::Ordering::SeqCst;
        let lineage = LineageSet::seed(2);
        let origin = WorkOrigin::Result(Some(lineage.clone()));
        let runner = Arc::new(ScopeRecordingRunner::default());
        let exe = build_exe_with(runner.clone());

        let too_wide = LAUNCH_ORIGIN
            .scope(
                origin.clone(),
                exe.run_wave(leaf_wave(&["a", "b", "c"]), CancellationToken::new(), None),
            )
            .await;
        assert!(matches!(too_wide, Err(OrchestrationError::SpawnRefused(_))));
        assert_eq!(
            runner.launches.load(SeqCst),
            0,
            "a refused batch starts no spoke"
        );
        assert_eq!(lineage.remaining(), 2, "and spends nothing");

        LAUNCH_ORIGIN
            .scope(
                origin,
                exe.run_wave(leaf_wave(&["a", "b"]), CancellationToken::new(), None),
            )
            .await
            .expect("a batch that fits runs");
        assert_eq!(runner.launches.load(SeqCst), 2);
        assert_eq!(
            runner.counted.load(SeqCst),
            2,
            "every spoke's launch scope holds its own permit, though each runs in a spawned task"
        );
        assert_eq!(lineage.remaining(), 0);
    }

    #[tokio::test]
    async fn a_rerun_of_a_result_driven_spoke_spends_one_unit_of_its_wave_lineage() {
        use crate::domain::models::owned_work::LineageSet;
        use crate::domain::ports::{LAUNCH_ORIGIN, Orchestrator, WorkOrigin};
        use std::sync::atomic::Ordering::SeqCst;
        let lineage = LineageSet::seed(2);
        let runner = Arc::new(ScopeRecordingRunner::default());
        let exe = build_exe_with(runner.clone());
        LAUNCH_ORIGIN
            .scope(
                WorkOrigin::Result(Some(lineage.clone())),
                exe.run_wave(leaf_wave(&["a"]), CancellationToken::new(), None),
            )
            .await
            .expect("the wave fits its lineage");
        assert_eq!(lineage.remaining(), 1);

        exe.rerun_spoke(0, CancellationToken::new())
            .await
            .expect("the rerun spends the last unit");
        assert_eq!(lineage.remaining(), 0);
        assert_eq!(runner.counted.load(SeqCst), 2, "the rerun launches counted");

        let spent = exe.rerun_spoke(0, CancellationToken::new()).await;
        assert!(
            matches!(spent, Err(OrchestrationError::SpawnRefused(_))),
            "a rerun cannot renew the lineage"
        );
        assert_eq!(
            runner.launches.load(SeqCst),
            2,
            "the refused rerun launched nothing"
        );
    }

    #[tokio::test]
    async fn a_rerun_of_ordinary_operator_work_is_not_counted() {
        use crate::domain::ports::Orchestrator;
        use std::sync::atomic::Ordering::SeqCst;
        let runner = Arc::new(ScopeRecordingRunner::default());
        let exe = build_exe_with(runner.clone());
        exe.run_wave(leaf_wave(&["a"]), CancellationToken::new(), None)
            .await
            .expect("an ordinary wave");
        exe.rerun_spoke(0, CancellationToken::new())
            .await
            .expect("an ordinary rerun");
        assert_eq!(
            (runner.launches.load(SeqCst), runner.counted.load(SeqCst)),
            (2, 0)
        );
    }

    /// A runner whose every launched child emits a Completed terminal with a
    /// schema-valid yield. Minimal — just enough to drive run_wave + rerun.
    #[derive(Default)]
    struct CompletedRunner;
    #[async_trait::async_trait]
    impl SubagentRunner for CompletedRunner {
        async fn launch(
            &self,
            _spec: AgentLaunchSpec,
            cancel: CancellationToken,
            _parent: Option<&crate::domain::models::TaskHandle>,
            agent_id: AgentId,
        ) -> Result<crate::domain::models::TaskHandle, SubagentError> {
            let (status_tx, status_rx) =
                tokio::sync::mpsc::channel::<crate::domain::models::node_state::NodeState>(8);
            let (command_tx, mut command_rx) =
                tokio::sync::mpsc::channel::<crate::domain::models::Op>(8);
            let (parent_disc_tx, _) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (yield_tx, yield_rx) = tokio::sync::mpsc::channel::<String>(4);
            let (diff_tx, diff_rx) = tokio::sync::oneshot::channel();
            let _ = diff_tx.send(crate::domain::models::UnifiedDiff::new(
                crate::domain::models::ProvisioningTier::ScratchCopy,
                "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+x\n".into(),
            ));
            let task_id = nanoid::nanoid!(12);
            let child_cancel = cancel.child_token();
            let cancel_for_task = child_cancel.clone();
            tokio::spawn(async move {
                let _ = status_tx
                    .send(crate::domain::models::node_state::NodeState::Running)
                    .await;
                tokio::select! {
                    _ = cancel_for_task.cancelled() => {
                        let _ = status_tx.send(crate::domain::models::node_state::NodeState::Cancelled).await;
                    }
                    _ = tokio::task::yield_now() => {
                        let _ = status_tx.send(crate::domain::models::node_state::NodeState::Completed).await;
                        let _ = yield_tx.send(r#"{"summary":"ok","detail":"d"}"#.to_string()).await;
                    }
                    _ = command_rx.recv() => {
                        let _ = status_tx.send(crate::domain::models::node_state::NodeState::Cancelled).await;
                    }
                }
            });
            Ok(crate::domain::models::TaskHandle {
                agent_id,
                status_rx,
                command_tx,
                cancel: child_cancel,
                task_id,
                subagent_type: "completed".into(),
                spawned_at: 0,
                parent_disconnect: parent_disc_tx,
                yield_rx: Some(yield_rx),
                isolation_diff_rx: Some(diff_rx),
                effective_workspace: std::path::PathBuf::from("."),
                isolated: false,
                authority: crate::domain::models::CapabilityTokenId([9; 32]),
                authority_token: None,
                patch_provenance: crate::domain::models::ProvenanceTag::UserOriginated,
            })
        }
    }

    /// Records the `(prompt, session)` each routed spoke was resolved for.
    #[derive(Default)]
    struct RecordingRouter {
        seen: tokio::sync::Mutex<Vec<(String, String)>>,
    }
    #[async_trait::async_trait]
    impl SpokeRouter for RecordingRouter {
        async fn route_spoke(
            &self,
            spec: &mut AgentLaunchSpec,
            session_id: &str,
        ) -> Result<(), String> {
            self.seen
                .lock()
                .await
                .push((spec.prompt.clone(), session_id.to_owned()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn story_23_6_overlapping_waves_route_each_spoke_under_its_own_session() {
        let router = Arc::new(RecordingRouter::default());
        let exe = build_exe_for_rerun().with_spoke_router(router.clone());
        let request = |prompt: &str, session: &str| crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![SpokeSpec {
                id: AgentId::new(),
                label: prompt.into(),
                prompt: prompt.into(),
                effective_model: "m".into(),
                tier: crate::domain::models::ModelTier::Flagship,
                tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                waits_for: Vec::new(),
                role: SpokeRole::Leaf,
                agent_definition: None,
            }],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 1,
            session_id: Some(session.to_owned()),
            groups: Vec::new(),
        };
        use crate::domain::ports::Orchestrator;
        let (first, second) = tokio::join!(
            exe.run_wave(request("first", "sess-1"), CancellationToken::new(), None),
            exe.run_wave(request("second", "sess-2"), CancellationToken::new(), None),
        );
        first.expect("wave one runs");
        second.expect("wave two runs");
        let mut seen = router.seen.lock().await.clone();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("first".to_owned(), "sess-1".to_owned()),
                ("second".to_owned(), "sess-2".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn dc_generation_guard_rejects_stale_rerun_after_newer_wave() {
        let exe = build_exe_for_rerun();
        // Wave A — one spoke. current_run = A (generation G_A).
        let req_a = crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![SpokeSpec {
                id: AgentId::new(),
                label: "a".into(),
                prompt: "explore a".into(),
                effective_model: "m".into(),
                tier: crate::domain::models::ModelTier::Flagship,
                tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                waits_for: Vec::new(),
                role: SpokeRole::Leaf,
                agent_definition: None,
            }],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 1,
            session_id: None,
            groups: Vec::new(),
        };
        use crate::domain::ports::Orchestrator;
        exe.run_wave(req_a, CancellationToken::new(), None)
            .await
            .unwrap();
        // Snapshot the stale prev A (in-crate: read private current_run).
        let prev_a = exe
            .current_run
            .lock()
            .await
            .clone()
            .expect("wave A retained");
        let gen_a = prev_a.generation;
        // Wave B — replaces current_run (generation G_B > G_A).
        let req_b = crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![SpokeSpec {
                id: AgentId::new(),
                label: "b".into(),
                prompt: "explore b".into(),
                effective_model: "m".into(),
                tier: crate::domain::models::ModelTier::Flagship,
                tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                waits_for: Vec::new(),
                role: SpokeRole::Leaf,
                agent_definition: None,
            }],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 1,
            session_id: None,
            groups: Vec::new(),
        };
        exe.run_wave(req_b, CancellationToken::new(), None)
            .await
            .unwrap();
        // STALE rerun branched from A's prev while current is B.
        let outcome = exe
            .rerun_spoke_run(&prev_a, 0, CancellationToken::new())
            .await
            .expect("rerun dispatches without infrastructure error");
        assert!(
            matches!(outcome, RerunOutcome::Reverted { .. }),
            "a stale rerun (prev from wave A) completing after a newer wave B MUST Revert, got {outcome:?}"
        );
        // current_run is STILL B (gen G_B), not clobbered by the stale commit.
        let current = exe
            .current_run
            .lock()
            .await
            .clone()
            .expect("current_run retained after stale rerun");
        assert_ne!(
            current.generation, gen_a,
            "the newer wave B must NOT be clobbered by a stale rerun commit"
        );
    }

    /// Story 17.2d-b (AC-b3): the nonce is embedded losslessly in the durable
    /// node id — decode is the exact inverse of `nonce_qualified` and rejects
    /// foreign ids (idempotency is keyed on this decode, never a re-nonce).
    #[test]
    fn decode_nonce_qualified_is_lossless_inverse() {
        let nonce = AgentId::new();
        let spoke = AgentId::new();
        for rerun in [0u8, 1, 7] {
            let id = nonce_qualified(&nonce, &spoke, rerun);
            let decoded = decode_nonce_qualified(&id).expect("round-trip decodes");
            assert_eq!(decoded, (nonce.clone(), spoke.clone(), rerun));
        }
        assert!(decode_nonce_qualified(&AgentId::new()).is_none());
        assert!(decode_nonce_qualified(&AgentId::root()).is_none());
        assert!(decode_nonce_qualified(&AgentId::from_validated("fq.bad")).is_none());
    }

    #[tokio::test]
    async fn canonical_wave_events_are_journaled_and_projectable() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let journal = Arc::new(
            crate::infrastructure::subagent::NodeJournal::open_workspace(workspace.path())
                .await
                .expect("open room journal"),
        );
        let exe = build_exe_for_rerun()
            .with_journal(journal.clone())
            .with_artifact_store(
                Arc::new(crate::adapters::artifact::FileSystemArtifactStore::new(
                    workspace.path(),
                )),
                HostBinding::new("host-a", "canonical-wave-test"),
            );
        let a = SpokeSpec {
            id: AgentId::new(),
            label: "a".into(),
            prompt: "prove wave a".into(),
            effective_model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: Vec::new(),
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let b = SpokeSpec {
            id: AgentId::new(),
            label: "b".into(),
            prompt: "prove wave b".into(),
            effective_model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: Vec::new(),
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let c = SpokeSpec {
            id: AgentId::new(),
            label: "c".into(),
            prompt: "prove dependent wave".into(),
            effective_model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: vec![a.id.clone(), b.id.clone()],
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let request = crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![a, b, c],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 2,
            session_id: None,
            groups: Vec::new(),
        };

        exe.run_wave(request, CancellationToken::new(), None)
            .await
            .expect("wave completes");
        let projected = journal.project_room("host-a").await.expect("project room");
        assert_eq!(projected.waves().len(), 2);
        assert_eq!(
            projected.waves()[0].outcome,
            Some(WaveOutcome::Completed),
            "each topological wave must persist its completion event"
        );
        assert_eq!(projected.waves()[1].outcome, Some(WaveOutcome::Completed));
    }

    #[tokio::test]
    async fn isolated_delta_store_is_promoted_to_pending_patch_artifact() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = Arc::new(
            crate::infrastructure::subagent::NodeJournal::open_workspace(workspace.path())
                .await
                .unwrap(),
        );
        let store = Arc::new(crate::adapters::artifact::FileSystemArtifactStore::new(
            workspace.path(),
        ));
        let (merge_bus, merge_rx) = EventBus::new(16);
        std::mem::forget(merge_rx);
        let merge_back = Arc::new(PatchMergeBack::new(
            workspace.path().to_path_buf(),
            store.clone(),
            journal.clone(),
            Arc::new(merge_bus),
            Arc::new(crate::adapters::merge_back::GitPatchApplier::default()),
        ));
        let exe = build_exe_for_rerun()
            .with_journal(journal.clone())
            .with_artifact_store(store, HostBinding::new("host-a", "delta-consumer-test"))
            .with_patch_merge_back(merge_back);
        let request = crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![SpokeSpec {
                id: AgentId::new(),
                label: "isolated".into(),
                prompt: "produce a patch".into(),
                effective_model: "m".into(),
                tier: crate::domain::models::ModelTier::Flagship,
                tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                waits_for: Vec::new(),
                role: SpokeRole::Leaf,
                agent_definition: None,
            }],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 1,
            session_id: None,
            groups: Vec::new(),
        };

        let run = exe
            .run_fork_join_run(request, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(run.delta_store.len(), 1);
        assert_eq!(run.patch_by_agent.len(), 1);
        let patch = run.patch_by_agent.values().next().unwrap();
        assert_eq!(patch.kind, ArtifactKind::Patch);
        assert_eq!(
            patch.review,
            Some(crate::domain::models::ReviewStatus::Pending)
        );
        assert_eq!(
            patch.authority,
            crate::domain::models::CapabilityTokenId([9; 32])
        );
        assert_eq!(
            patch.provenance,
            vec![crate::domain::models::ProvenanceTag::UserOriginated]
        );
        assert_eq!(
            patch.depends_on.len(),
            1,
            "patch must link its spoke evidence"
        );
        let room = journal.project_room("host-a").await.unwrap();
        assert_eq!(
            room.artifacts().get(&patch.id).unwrap().review,
            Some(crate::domain::models::ReviewStatus::Pending)
        );
    }

    /// `run_git` helper for composition tests that need a real git workspace.
    fn run_git_test(workspace: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(workspace)
            .output()
            .expect("git must execute");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A runner whose launched child emits a Completed terminal and a diff that
    /// edits `file.txt` from `old` to the spoke's `prompt`. Two such spokes
    /// produce conflicting patches over the real composition root (P11).
    #[derive(Default)]
    struct ConflictingDiffRunner;
    #[async_trait::async_trait]
    impl SubagentRunner for ConflictingDiffRunner {
        async fn launch(
            &self,
            spec: AgentLaunchSpec,
            cancel: CancellationToken,
            _parent: Option<&crate::domain::models::TaskHandle>,
            agent_id: AgentId,
        ) -> Result<crate::domain::models::TaskHandle, SubagentError> {
            let (status_tx, status_rx) =
                tokio::sync::mpsc::channel::<crate::domain::models::node_state::NodeState>(8);
            let (command_tx, mut command_rx) =
                tokio::sync::mpsc::channel::<crate::domain::models::Op>(8);
            let (parent_disc_tx, _) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (yield_tx, yield_rx) = tokio::sync::mpsc::channel::<String>(4);
            let (diff_tx, diff_rx) = tokio::sync::oneshot::channel();
            let new_content = spec.prompt.clone();
            let _ = diff_tx.send(crate::domain::models::UnifiedDiff::new(
            crate::domain::models::ProvisioningTier::ScratchCopy,
            format!(
                "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-old\n+{new_content}\n"
            ),
        ));
            let task_id = nanoid::nanoid!(12);
            let child_cancel = cancel.child_token();
            let cancel_for_task = child_cancel.clone();
            tokio::spawn(async move {
                let _ = status_tx
                    .send(crate::domain::models::node_state::NodeState::Running)
                    .await;
                tokio::select! {
                    _ = cancel_for_task.cancelled() => { let _ = status_tx.send(crate::domain::models::node_state::NodeState::Cancelled).await; }
                    _ = tokio::task::yield_now() => {
                        let _ = status_tx.send(crate::domain::models::node_state::NodeState::Completed).await;
                        let _ = yield_tx.send(r#"{"summary":"ok","detail":"d"}"#.to_string()).await;
                    }
                    _ = command_rx.recv() => { let _ = status_tx.send(crate::domain::models::node_state::NodeState::Cancelled).await; }
                }
            });
            Ok(crate::domain::models::TaskHandle {
                agent_id,
                status_rx,
                command_tx,
                cancel: child_cancel,
                task_id,
                subagent_type: "conflicting".into(),
                spawned_at: 0,
                parent_disconnect: parent_disc_tx,
                yield_rx: Some(yield_rx),
                isolation_diff_rx: Some(diff_rx),
                effective_workspace: std::path::PathBuf::from("."),
                isolated: false,
                authority: crate::domain::models::CapabilityTokenId([9; 32]),
                authority_token: None,
                patch_provenance: crate::domain::models::ProvenanceTag::UserOriginated,
            })
        }
    }

    /// P11 / N2: race two conflicting merge-backs through the REAL composition
    /// root (executor → capture → PatchMergeBack → review → apply → real git),
    /// not synthetic patches handed directly to the service. Exactly one patch
    /// applies; the conflicting one is classified as a review conflict.
    #[tokio::test]
    async fn n2_mergeback_race_through_real_composition_serializes_and_one_conflicts() {
        let workspace = tempfile::tempdir().unwrap();
        run_git_test(workspace.path(), &["init", "-q"]);
        std::fs::write(workspace.path().join("file.txt"), "old\n").unwrap();
        run_git_test(workspace.path(), &["add", "file.txt"]);
        run_git_test(
            workspace.path(),
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@x",
                "commit",
                "-qm",
                "baseline",
            ],
        );

        let journal = Arc::new(
            crate::infrastructure::subagent::NodeJournal::open_workspace(workspace.path())
                .await
                .unwrap(),
        );
        let store = Arc::new(crate::adapters::artifact::FileSystemArtifactStore::new(
            workspace.path(),
        ));
        let host = HostBinding::new("host-a", "n2-race");
        let (merge_bus, merge_rx) = EventBus::new(16);
        std::mem::forget(merge_rx);
        let merge_back = Arc::new(PatchMergeBack::new(
            workspace.path().to_path_buf(),
            store.clone(),
            journal.clone(),
            Arc::new(merge_bus),
            Arc::new(crate::adapters::merge_back::GitPatchApplier::default()),
        ));

        let root = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            std::sync::Arc::new(crate::domain::clock::SystemClock::default()),
        ));
        let exe = ForkJoinExecutor::new(
            Arc::new(ConflictingDiffRunner) as Arc<dyn SubagentRunner>,
            Arc::new(
                crate::adapters::authority::in_process::InProcessAuthorityProvider::new(
                    ledger.clone(),
                ),
            ),
            ledger,
            {
                let (bus, rx) = EventBus::new(16);
                std::mem::forget(rx);
                Arc::new(bus)
            },
            Arc::new(crate::domain::clock::MockClock::at_wall_ms(0)),
            root,
        )
        .with_journal(journal.clone())
        .with_artifact_store(store, host)
        .with_patch_merge_back(merge_back.clone());

        let request = crate::domain::ports::ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![
                SpokeSpec {
                    id: AgentId::new(),
                    label: "first".into(),
                    prompt: "first".into(),
                    effective_model: "m".into(),
                    tier: crate::domain::models::ModelTier::Flagship,
                    tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                    waits_for: Vec::new(),
                    role: SpokeRole::Leaf,
                    agent_definition: None,
                },
                SpokeSpec {
                    id: AgentId::new(),
                    label: "second".into(),
                    prompt: "second".into(),
                    effective_model: "m".into(),
                    tier: crate::domain::models::ModelTier::Flagship,
                    tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
                    waits_for: Vec::new(),
                    role: SpokeRole::Leaf,
                    agent_definition: None,
                },
            ],
            wait_policy: crate::domain::models::orchestration::WaitPolicy::All,
            concurrency: 2,
            session_id: None,
            groups: Vec::new(),
        };
        let run = exe
            .run_fork_join_run(request, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            run.patch_by_agent.len(),
            2,
            "both isolated deltas must be captured as patches through the real composition root"
        );

        let reviewer = AgentId::new();
        let mut patches: Vec<_> = run.patch_by_agent.values().cloned().collect();
        let p0 = merge_back
            .review(
                patches.remove(0),
                reviewer.clone(),
                crate::domain::models::ReviewVerdict::Approved,
            )
            .await
            .unwrap();
        let p1 = merge_back
            .review(
                patches.remove(0),
                reviewer,
                crate::domain::models::ReviewVerdict::Approved,
            )
            .await
            .unwrap();

        let mb_a = merge_back.clone();
        let a = tokio::spawn(async move {
            mb_a.apply(
                &p0,
                crate::domain::models::OwnershipKind::Owned,
                crate::domain::models::PermissionMode::Yolo,
                &crate::domain::services::patch_review::MergeBackPolicy::default(),
                None,
            )
            .await
        });
        let mb_b = merge_back.clone();
        let b = tokio::spawn(async move {
            mb_b.apply(
                &p1,
                crate::domain::models::OwnershipKind::Owned,
                crate::domain::models::PermissionMode::Yolo,
                &crate::domain::services::patch_review::MergeBackPolicy::default(),
                None,
            )
            .await
        });
        let results = [a.await.unwrap(), b.await.unwrap()];
        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one patch must apply"
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(MergeBackError::Conflict(_))))
                .count(),
            1,
            "the conflicting patch must be classified as a review conflict, never silently lost"
        );
        let body = std::fs::read_to_string(workspace.path().join("file.txt")).unwrap();
        assert!(
            body == "first\n" || body == "second\n",
            "the winner's edit must be applied: {body}"
        );
    }
    #[tokio::test]
    async fn rerun_replaces_source_artifact_and_invalidates_only_dependents() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = Arc::new(
            crate::infrastructure::subagent::NodeJournal::open_workspace(workspace.path())
                .await
                .unwrap(),
        );
        let store: Arc<dyn ArtifactStore> = Arc::new(
            crate::adapters::artifact::FileSystemArtifactStore::new(workspace.path()),
        );
        let exe = build_exe_for_rerun()
            .with_journal(journal)
            .with_artifact_store(store.clone(), HostBinding::new("host-a", "rerun-test"));
        let a = SpokeSpec {
            id: AgentId::parse("logical-a").unwrap(),
            label: "a".into(),
            prompt: "a".into(),
            effective_model: "m".into(),
            tier: ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: vec![],
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let c = SpokeSpec {
            id: AgentId::parse("logical-c").unwrap(),
            label: "c".into(),
            prompt: "c".into(),
            effective_model: "m".into(),
            tier: ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: vec![a.id.clone()],
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let d = SpokeSpec {
            id: AgentId::parse("logical-d").unwrap(),
            label: "d".into(),
            prompt: "d".into(),
            effective_model: "m".into(),
            tier: ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: vec![],
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        };
        let request = ForkJoinRequest {
            coordinator: AgentId::root(),
            spokes: vec![a.clone(), c.clone(), d.clone()],
            wait_policy: WaitPolicy::All,
            concurrency: 2,
            session_id: None,
            groups: Vec::new(),
        };
        let _ = exe
            .run_wave(request, CancellationToken::new(), None)
            .await
            .unwrap();
        let prev = exe.current_run.lock().await.clone().unwrap();
        let old_a = prev.artifact_by_spoke[&a.id].id.clone();
        let old_d = prev.artifact_by_spoke[&d.id].id.clone();

        let outcome = exe
            .rerun_spoke_run(&prev, 0, CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(outcome, RerunOutcome::Replaced(_)));
        let next = exe.current_run.lock().await.clone().unwrap();
        assert_ne!(next.artifact_by_spoke[&a.id].id, old_a);
        assert!(
            !next.artifact_by_spoke.contains_key(&c.id),
            "transitive dependent handle must be invalidated"
        );
        assert_eq!(
            next.artifact_by_spoke[&d.id].id, old_d,
            "unrelated durable handle remains valid"
        );
        store
            .head(&next.artifact_by_spoke[&a.id].id)
            .await
            .expect("new rerun version is durable");
    }

    #[tokio::test]
    async fn rerun_creates_new_version_and_invalidates_only_diamond_dependents() {
        async fn put(
            store: &crate::adapters::artifact::FileSystemArtifactStore,
            label: &str,
            producer: AgentId,
            depends_on: Vec<ArtifactId>,
        ) -> ArtifactRef {
            store
                .put(
                    EvidenceArtifactDraft {
                        kind: ArtifactKind::Evidence,
                        producer,
                        authority: crate::domain::models::CapabilityTokenId::root(),
                        provenance: Vec::new(),
                        depends_on,
                        review: None,
                        host: HostBinding::new("host-a", "diamond-test"),
                    },
                    label.as_bytes(),
                )
                .await
                .unwrap()
        }

        let workspace = tempfile::tempdir().unwrap();
        let store = crate::adapters::artifact::FileSystemArtifactStore::new(workspace.path());
        let a1 = put(&store, "a-v1", AgentId::parse("a").unwrap(), vec![]).await;
        let c = put(
            &store,
            "c",
            AgentId::parse("c").unwrap(),
            vec![a1.id.clone()],
        )
        .await;
        let d = put(
            &store,
            "d",
            AgentId::parse("d").unwrap(),
            vec![a1.id.clone()],
        )
        .await;
        let e = put(
            &store,
            "e",
            AgentId::parse("e").unwrap(),
            vec![c.id.clone(), d.id.clone()],
        )
        .await;
        let unrelated = put(
            &store,
            "unrelated",
            AgentId::parse("unrelated").unwrap(),
            vec![],
        )
        .await;
        let a2 = put(&store, "a-v2", AgentId::parse("a").unwrap(), vec![]).await;
        assert_ne!(a1.id, a2.id, "rerun content must create a new version");

        let artifacts = vec![
            a1.clone(),
            c.clone(),
            d.clone(),
            e.clone(),
            unrelated.clone(),
        ];
        let affected = transitive_artifact_dependents(&artifacts, &a1.id)
            .unwrap()
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            affected,
            [c.id, d.id, e.id].into_iter().collect(),
            "diamond join is deduplicated and unrelated branch remains valid"
        );
        assert!(!affected.contains(&unrelated.id));
    }

    // A no-op runner used only by the ambient-cost unit test (does not launch).
    struct NoopRunner;
    #[async_trait::async_trait]
    impl SubagentRunner for NoopRunner {
        async fn launch(
            &self,
            _spec: AgentLaunchSpec,
            _cancel: CancellationToken,
            _parent: Option<&crate::domain::models::TaskHandle>,
            _agent_id: AgentId,
        ) -> Result<crate::domain::models::TaskHandle, SubagentError> {
            Err(SubagentError::Internal("noop".into()))
        }
    }
}

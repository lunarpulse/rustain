//! Turn orchestrator with tool execution loop.
//! Sprint 1 pattern: stream → collect tool calls → execute → loop.

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::events::AppEvent;
use crate::domain::models::checkpoint::CheckpointId;
use crate::domain::models::failover::{render_stop, render_switch};
use crate::domain::models::local_trace::{OperationOutcome, ProviderSpan};
use crate::domain::models::{
    CompletionOptions, EscalationReason, Message, MessageRole, NotCapturedReason, NoticeLevel,
    ProvenanceTag, StepKind, StopReason, StreamChunk, TokenUsage, ToolCall, ToolCallInfo,
    ToolResultMessage, ToolUseMessage, TurnOrigin, UsageInfo, UsageLedgerEntry, UsageProvenance,
    WriteDiffState,
};
use crate::domain::ports::local_trace::{TraceRecorder, warn_recording_failed_once};
use crate::domain::ports::{
    BackgroundHost, OwnedCall, OwnerKey, ParentRoute, SecurityPort, StoragePort, StreamingProvider,
    ToolSetPort, UsageLedgerPort, WorkOrigin,
};
use crate::domain::services::model_router::ResolvedModel;
use crate::domain::services::tool_scheduler::{ToolExecutionBound, ToolScheduler, TurnHooks};

use super::ask_limits::{AskExecution, Interruption, deadline_elapsed, interruptible};
use super::failover::{Next, TERMINAL_GRACE, TurnRoute, estimated_request_tokens};
use crate::infrastructure::subagent::{DailyFunding, DailyGrant};

/// Request-local material assembled for one replacement destination of a
/// routed turn, from the same canonical turn but for ITS context window.
pub(super) struct DestinationRequest {
    pub(super) messages: Vec<Message>,
    pub(super) system_prompt: String,
    /// The output reservation that fits the destination's window with the
    /// fitted request.
    pub(super) max_tokens: u32,
}

tokio::task_local! {
    /// Scoped around exactly one local producer task by its driver: the
    /// material of each target after the primary, by plan index minus one.
    pub(super) static DESTINATIONS: Vec<Option<DestinationRequest>>;
}

tokio::task_local! {
    /// Story 22.5: the effort the driver snapshotted for this turn (the requested value, before
    /// per-model resolution), scoped around the turn by its driver. Each `task` call carries it
    /// to its child, which resolves it against its own model. Absent means the provider default.
    pub static REQUESTED_EFFORT: crate::domain::models::reasoning::Reasoning;
}

tokio::task_local! {
    /// Story 23.2b (2br): the operator's hook state for the ONE turn scoped around it by its
    /// host (`ask`, the TUI driver, the ACP agent, the daemon runtime). It is the turn's own: a
    /// scheduler is shared by every turn of a surface, so a runner kept there could be consulted,
    /// closed or joined by another turn. Absent means no hook can run in this turn. A spawned
    /// task does not inherit it, so a subagent or a child never reaches the parent's runner.
    pub static HOOKS: HookScope;
}

tokio::task_local! {
    /// What the host of a writable interactive tab scoped around the ONE turn it started:
    /// the session that owns background work, the grant it runs under and the origin of the
    /// turn's work. Absent for every other host and tab (`ask`, ACP, the daemon, a read-only
    /// tab, an attach client), so none of them can build an [`OwnedCall`]. A spawned task
    /// does not inherit it.
    pub static OWNED_TURN: OwnedTurnScope;
}

tokio::task_local! {
    /// The plan file this turn's model was told to write, scoped around the turn by its driver.
    /// The host's current plan file may change while the turn runs. A spawned task does not
    /// inherit it, so a subagent has none.
    static PLAN_FILE: std::path::PathBuf;
}

/// Run one turn whose model was told to write `plan_file` (`None`: it was told of none).
pub async fn with_plan_file<F: Future>(
    plan_file: Option<std::path::PathBuf>,
    turn: F,
) -> F::Output {
    match plan_file {
        Some(path) => PLAN_FILE.scope(path, turn).await,
        None => turn.await,
    }
}

/// The trusted host facts of one writable-tab turn (see [`OWNED_TURN`]).
#[derive(Clone)]
pub struct OwnedTurnScope {
    pub owner: OwnerKey,
    pub grant: crate::domain::models::CapabilityToken,
    pub session_cancel: CancellationToken,
    pub origin: WorkOrigin,
}

/// Run one turn with `scope` as its owner facts (`None`: the turn has none).
pub async fn with_owned_turn<F: Future>(scope: Option<OwnedTurnScope>, turn: F) -> F::Output {
    match scope {
        Some(scope) => OWNED_TURN.scope(scope, turn).await,
        None => turn.await,
    }
}

/// The route of the provider this attempt is dispatched to, sampled at the dispatch itself: a
/// router answers for the delegate it would use, never for its own (always unproven) identity.
fn sample_parent_route(dispatch: &Arc<dyn StreamingProvider>, model: &str) -> ParentRoute {
    let delegate = dispatch.delegate(None);
    let served: &dyn StreamingProvider = delegate.as_deref().unwrap_or(dispatch.as_ref());
    ParentRoute {
        provider_id: served.provider_id(),
        model: model.to_owned(),
        acceptance: served.supports_request_evidence(),
    }
}

/// What the host of this turn says about background work, handed to the scheduler with each
/// batch. A call description exists only when the host scoped owner facts around this turn and
/// a dispatch sampled its route; every other turn carries the reason its host starts none. An
/// operator's turn whose context holds material the operator did not write (a fetched page, a
/// peer's text) starts no background work either, because that material would be spending the
/// operator's lineage; its blocking calls run as in any turn without owner facts. A
/// result-driven turn keeps its lineage: everything it starts is metered.
fn background_for(
    scope: Option<&OwnedTurnScope>,
    route: Option<&ParentRoute>,
    context_tainted: bool,
    foreign_taint: bool,
    refusal: &'static str,
    agent: Option<&crate::domain::models::AgentToolRestriction>,
    skill: Option<&crate::domain::models::SkillToolRestriction>,
) -> BackgroundHost {
    let Some((scope, route)) = scope.zip(route) else {
        return BackgroundHost::Refused(refusal);
    };
    // Work a restricted result-driven turn starts keeps that mark: its results are never again
    // the operator's own, for this lineage and everything that descends from it.
    if foreign_taint && let WorkOrigin::Result(Some(lineage)) = &scope.origin {
        lineage.mark_restricted();
    }
    let call = OwnedCall {
        owner: scope.owner.clone(),
        grant: scope.grant.clone(),
        restrictions: crate::domain::models::DelegationRestrictions::new(
            agent.cloned(),
            skill.cloned(),
        ),
        session_cancel: scope.session_cancel.clone(),
        parent_route: route.clone(),
        origin: scope.origin.clone(),
    };
    if context_tainted && matches!(scope.origin, WorkOrigin::Operator(_)) {
        // The owner can still read what its own tasks wrote: that launches and spends nothing.
        return BackgroundHost::ReadOnly {
            call,
            reason: TAINTED_TURN,
        };
    }
    BackgroundHost::Owned(call)
}

/// Why an operator's turn with foreign material in its context starts no background work.
const TAINTED_TURN: &str = "this turn holds material its operator did not write";

#[cfg(test)]
mod background_for_tests {
    use super::*;
    use crate::domain::models::owned_work::LineageSet;

    fn host(origin: WorkOrigin, tainted: bool) -> BackgroundHost {
        host_with(origin, tainted, tainted)
    }

    fn host_with(origin: WorkOrigin, tainted: bool, foreign: bool) -> BackgroundHost {
        let scope = OwnedTurnScope {
            owner: crate::domain::ports::OwnerKey {
                tab: 0,
                conversation: "conv".to_owned(),
                incarnation:
                    crate::domain::models::conversation_delivery::SessionIncarnation::from_bytes(
                        [1; 16],
                    ),
            },
            grant: crate::domain::models::CapabilityToken::r1_root(
                crate::domain::models::AgentId::root(),
            ),
            session_cancel: CancellationToken::new(),
            origin,
        };
        let route = ParentRoute {
            provider_id: "anthropic".to_owned(),
            model: "m".to_owned(),
            acceptance: true,
        };
        background_for(
            Some(&scope),
            Some(&route),
            tainted,
            foreign,
            "no host",
            None,
            None,
        )
    }

    #[test]
    fn foreign_material_stops_background_work_and_leaves_blocking_calls_alone() {
        assert!(matches!(
            host(WorkOrigin::operator(), false),
            BackgroundHost::Owned(_)
        ));
        // `ReadOnly` is the answer under which the tool set runs a blocking call exactly as
        // without owner facts (an owned call with no lineage would refuse that call too) and
        // still lets the owner read its own tasks' output.
        assert!(matches!(
            host(WorkOrigin::operator(), true),
            BackgroundHost::ReadOnly {
                reason: TAINTED_TURN,
                ..
            }
        ));
    }

    /// A result-driven turn that holds foreign material marks its lineage, so the wake of what it
    /// started asks like any other party's; a clean one leaves the lineage the operator's own.
    #[test]
    fn work_a_restricted_wake_starts_keeps_its_lineage_restricted() {
        let clean = LineageSet::seed(2);
        let _ = host_with(WorkOrigin::Result(Some(clean.clone())), false, false);
        assert!(!clean.is_restricted());
        let marked = LineageSet::seed(2);
        let child = marked.union(&LineageSet::seed(1));
        let _ = host_with(WorkOrigin::Result(Some(child)), true, true);
        assert!(
            marked.is_restricted(),
            "the lineage the launch descends from is marked"
        );
    }

    #[test]
    fn foreign_material_never_frees_a_result_driven_turn_from_its_lineage() {
        let lineage = LineageSet::seed(1);
        let BackgroundHost::Owned(call) = host(WorkOrigin::Result(Some(lineage)), true) else {
            panic!("a result-driven turn keeps its owner facts");
        };
        assert_eq!(
            call.origin.reserve_launches(1).map(|c| c.len()).ok(),
            Some(1)
        );
        assert!(call.origin.reserve_launches(2).is_err());
        assert!(matches!(
            host(WorkOrigin::Result(None), true),
            BackgroundHost::Owned(call) if call.origin.reserve_launches(1).is_err()
        ));
    }
}

/// What a host scoped around a turn about the operator's hooks (see [`HOOKS`]).
#[derive(Clone)]
pub enum HookScope {
    /// The turn runs under this hook state.
    Active(Arc<TurnHooks>),
    /// A registration exists but cannot be proved trustworthy or confined: the turn is refused
    /// before any provider request, with this operator-facing reason. Never "no hooks".
    Refused(String),
}

/// Run one turn with `scope` as its hook state (`None`: the turn runs no hook).
pub async fn with_hooks<F: Future>(scope: Option<HookScope>, turn: F) -> F::Output {
    match scope {
        Some(scope) => HOOKS.scope(scope, turn).await,
        None => turn.await,
    }
}

/// Execute a turn: stream completion, execute tools, loop until EndTurn.
///
/// The agentic loop:
/// 1. Call stream_completion with current messages
/// 2. Forward all chunks as AppEvent::ProviderChunk
/// 3. On TurnComplete(ToolUse): execute tools, append results, loop to 1
/// 4. On TurnComplete(EndTurn): done
/// Maximum number of tool execution loop iterations before forcing termination.
const MAX_TOOL_ITERATIONS: usize = 256;

/// Shown when the provider stopped for tool use but sent no tool call.
const TOOL_USE_WITHOUT_CALL_ERROR: &str =
    "The provider stopped for tool use but sent no tool call; the reply is incomplete.";

/// Shown when a decoder hands over a completion the provider never itself
/// terminated with: the response is incomplete, not a finished reply.
const INFERRED_TERMINAL_ERROR: &str = "The provider stream ended without the provider's own completion record; the reply is incomplete.";

fn checked_add_attempt_usage(a: &UsageInfo, b: &UsageInfo) -> Option<UsageInfo> {
    fn add_optional(a: Option<u32>, b: Option<u32>) -> Option<Option<u32>> {
        match (a, b) {
            (Some(a), Some(b)) => a.checked_add(b).map(Some),
            _ => Some(a.or(b)),
        }
    }

    Some(UsageInfo {
        input_tokens: a.input_tokens.checked_add(b.input_tokens)?,
        output_tokens: a.output_tokens.checked_add(b.output_tokens)?,
        cache_creation_input_tokens: add_optional(
            a.cache_creation_input_tokens,
            b.cache_creation_input_tokens,
        )?,
        cache_read_input_tokens: add_optional(
            a.cache_read_input_tokens,
            b.cache_read_input_tokens,
        )?,
        reasoning_tokens: add_optional(a.reasoning_tokens, b.reasoning_tokens)?,
        counters_observed: true,
    })
}

enum AttemptProof {
    Unproved,
    Display,
    Snapshot(UsageInfo),
}

fn same_usage_amount(a: &UsageInfo, b: &UsageInfo) -> bool {
    a.input_tokens == b.input_tokens
        && a.output_tokens == b.output_tokens
        && a.cache_creation_input_tokens == b.cache_creation_input_tokens
        && a.cache_read_input_tokens == b.cache_read_input_tokens
        && a.reasoning_tokens == b.reasoning_tokens
}

/// Story 23.8 AC2 — the measured span of one admitted provider operation.
///
/// Exists once per loop iteration. With no recorder it holds nothing and does
/// no clock, entropy or allocation work. The span starts on the first poll of
/// the admitted provider future, is frozen the moment the operation resolves or
/// is interrupted (before any ledger or tool work), and is appended after the
/// accounting settles. Dropping the guard — the admitted future being dropped
/// at any await — appends an already frozen span unchanged, or an `aborted`
/// one measured at drop, and never writes a span twice.
struct SpanGuard<'a> {
    target: Option<(&'a TraceRecorder, &'a str)>,
    state: SpanState,
    /// The owning trace of the whole turn: minted by its first operation and
    /// reused by every later one (a replacement attempt, a continuation), so a
    /// switch yields distinct span ids under one trace.
    trace: Option<[u8; 16]>,
    /// The span id minted for the running operation, kept after it freezes so a
    /// child launched by its tool calls can name it as parent.
    span_id: Option<[u8; 8]>,
}

enum SpanState {
    Idle,
    Running {
        trace_id: [u8; 16],
        span_id: [u8; 8],
        start_unix_nano: u64,
        started: std::time::Instant,
    },
    Frozen(ProviderSpan),
    Done,
}

impl<'a> SpanGuard<'a> {
    fn new(recording: Option<&'a TraceRecorder>, session_id: &'a str) -> Self {
        Self {
            target: recording.map(|recorder| (recorder, session_id)),
            state: SpanState::Idle,
            trace: None,
            span_id: None,
        }
    }

    /// Join the turn's owning trace, if an earlier operation already minted it.
    fn with_trace(mut self, trace: Option<[u8; 16]>) -> Self {
        self.trace = trace;
        self
    }

    /// Start the span. Called once, immediately before `stream_completion`.
    fn start(&mut self) {
        use rand_core::{OsRng, RngCore};

        if self.target.is_none() || !matches!(self.state, SpanState::Idle) {
            return;
        }
        let mut trace_id = self.trace.unwrap_or([0u8; 16]);
        let mut span_id = [0u8; 8];
        let ids = ((self.trace.is_some() || OsRng.try_fill_bytes(&mut trace_id).is_ok())
            && OsRng.try_fill_bytes(&mut span_id).is_ok())
        .then_some((trace_id, span_id));
        // The wall-clock start and the monotonic start are taken together,
        // last, so nothing sits between them and the provider call.
        let start_unix_nano = unix_nanos_now();
        let started = span_now();
        self.begin(ids, start_unix_nano, started);
        if let SpanState::Running {
            trace_id, span_id, ..
        } = &self.state
        {
            self.trace = Some(*trace_id);
            self.span_id = Some(*span_id);
        }
    }

    fn begin(
        &mut self,
        ids: Option<([u8; 16], [u8; 8])>,
        start_unix_nano: Option<u64>,
        started: std::time::Instant,
    ) {
        self.state = match (ids, start_unix_nano) {
            (Some((trace_id, span_id)), Some(start_unix_nano))
                if trace_id != [0u8; 16] && span_id != [0u8; 8] =>
            {
                SpanState::Running {
                    trace_id,
                    span_id,
                    start_unix_nano,
                    started,
                }
            }
            _ => {
                warn_recording_failed_once();
                SpanState::Done
            }
        };
    }

    /// Freeze the measurement now. The first outcome wins; later calls and a
    /// guard that never started do nothing.
    fn freeze(&mut self, outcome: OperationOutcome) {
        let elapsed = match &self.state {
            SpanState::Running { started, .. } => span_now().saturating_duration_since(*started),
            _ => return,
        };
        self.freeze_after(outcome, elapsed);
    }

    fn freeze_after(&mut self, outcome: OperationOutcome, elapsed: std::time::Duration) {
        if !self.is_running() {
            return;
        }
        let SpanState::Running {
            trace_id,
            span_id,
            start_unix_nano,
            ..
        } = std::mem::replace(&mut self.state, SpanState::Done)
        else {
            return;
        };
        let span = u64::try_from(elapsed.as_nanos())
            .ok()
            .and_then(|elapsed| start_unix_nano.checked_add(elapsed))
            .map(|end| {
                ProviderSpan::from_id_bytes(&trace_id, &span_id, start_unix_nano, end, outcome)
            })
            .filter(|span| span.validate().is_ok());
        match span {
            Some(span) => self.state = SpanState::Frozen(span),
            None => warn_recording_failed_once(),
        }
    }

    /// Append the frozen span, if any. Idempotent.
    fn record(&mut self) {
        match std::mem::replace(&mut self.state, SpanState::Done) {
            SpanState::Frozen(span) => {
                if let Some((recorder, session_id)) = self.target {
                    recorder.record(session_id, span);
                }
            }
            other => self.state = other,
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.state, SpanState::Running { .. })
    }
}

impl Drop for SpanGuard<'_> {
    fn drop(&mut self) {
        self.freeze(OperationOutcome::Aborted);
        self.record();
    }
}

/// Owns the receipt of one admitted provider operation until its own settlement
/// takes it. If the turn task is dropped or aborted after admission (a TUI
/// interrupt or retirement aborts the producer task), the drop appends an
/// unproved, zero-usage row from a detached task, so the admitted operation
/// never leaves the ledger without a row.
struct UnsettledReceipt {
    ledger: Arc<dyn UsageLedgerPort>,
    entry: Option<UsageLedgerEntry>,
    /// Set once the operation is admitted; a drop before admission writes nothing.
    armed: bool,
    /// Counted from construction (before the provider call can be aborted) until
    /// the settlement ends: shutdown never sees zero while a receipt is owed.
    pending: Option<PendingReceipt>,
    /// The operation's hold on the daily spend cap (Story 26.11), settled with its row.
    daily: Option<DailyGrant>,
}

// The daemon's daily-cap funding for the turns it runs (Story 26.11). A daemon with a cap sets
// it around every turn it spawns; every other caller (standalone, cron without a daemon,
// tests) has none and is unchanged.
tokio::task_local! {
    pub static DAILY_FUNDING: Arc<DailyFunding>;
}

/// The operation's row under the cap: the hold's identity, and the worst case as its counters
/// unless its usage was proved.
fn under_cap(entry: &mut UsageLedgerEntry, grant: &DailyGrant, proved: bool) {
    grant.stamp(entry);
    if !proved {
        entry.usage = TokenUsage {
            parent_ctx: entry.usage.parent_ctx,
            ..grant.worst_case_usage().clone()
        };
    }
}

impl UnsettledReceipt {
    fn new(ledger: Arc<dyn UsageLedgerPort>, entry: UsageLedgerEntry) -> Self {
        Self {
            ledger,
            entry: Some(entry),
            armed: false,
            pending: Some(PendingReceipt::new()),
            daily: None,
        }
    }

    /// The row template, handed to the settlement that now owns the append.
    fn take(&mut self) -> UsageLedgerEntry {
        self.armed = false;
        self.entry
            .take()
            .expect("the receipt template is taken once, by the settlement")
    }
}

impl Drop for UnsettledReceipt {
    fn drop(&mut self) {
        let pending = self.pending.take();
        let daily = self.daily.take();
        if !self.armed {
            return;
        }
        let Some(mut entry) = self.entry.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("Usage receipt of an abandoned provider call could not be settled");
            return;
        };
        entry.timestamp_ms = chrono::Utc::now().timestamp_millis();
        if let Some(grant) = &daily {
            // Abandoned: its usage is unknown, so the row carries the worst case.
            under_cap(&mut entry, grant, false);
        }
        let ledger = Arc::clone(&self.ledger);
        let pending = pending.unwrap_or_else(PendingReceipt::new);
        drop(runtime.spawn(async move {
            let _pending = pending;
            let append = ledger.append(entry);
            let written = match daily {
                Some(grant) => grant.settle(append).await,
                None => append.await,
            };
            if let Err(e) = written {
                tracing::error!("Usage ledger append failed for an abandoned call: {e}");
            }
        }));
    }
}

/// Append `entry` from a task the caller cannot abort: once started, the write
/// completes even if the turn task is dropped while awaiting it.
async fn append_owned(
    ledger: &Arc<dyn UsageLedgerPort>,
    entry: UsageLedgerEntry,
) -> Result<(), crate::domain::errors::StorageError> {
    let ledger = Arc::clone(ledger);
    let pending = PendingReceipt::new();
    tokio::spawn(async move {
        let _pending = pending;
        let result = ledger.append(entry).await;
        if let Err(e) = &result {
            tracing::error!("Usage ledger append failed: {e}");
        }
        result
    })
    .await
    .map_err(|e| crate::domain::errors::StorageError::IoError(format!("usage receipt task: {e}")))?
}

/// Outstanding receipt appends per runtime: a runtime waits only for its own, so
/// independent runtimes sharing a process (tests) never wait on each other.
static PENDING_RECEIPTS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<tokio::runtime::Id, usize>>,
> = std::sync::LazyLock::new(Default::default);
static RECEIPTS_IDLE: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn pending_receipts(runtime: tokio::runtime::Id) -> usize {
    PENDING_RECEIPTS.lock().get(&runtime).copied().unwrap_or(0)
}

/// One receipt append that outlives the turn task that started it (a detached
/// settlement, or an append whose awaiting turn was aborted). Counted from the
/// moment it is created until its task ends.
struct PendingReceipt(Option<tokio::runtime::Id>);

impl PendingReceipt {
    fn new() -> Self {
        let runtime = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
        if let Some(id) = runtime {
            *PENDING_RECEIPTS.lock().entry(id).or_insert(0) += 1;
        }
        Self(runtime)
    }
}

impl Drop for PendingReceipt {
    fn drop(&mut self) {
        let Some(id) = self.0 else { return };
        let mut pending = PENDING_RECEIPTS.lock();
        if let Some(count) = pending.get_mut(&id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&id);
                drop(pending);
                RECEIPTS_IDLE.notify_waiters();
            }
        }
    }
}

/// Wait, at most `limit`, until every outstanding receipt append of the calling
/// runtime has finished. Quit and shutdown call this so an interrupted
/// foreground call's row is not lost to process exit. Returns whether all of
/// them finished.
pub(super) async fn await_receipt_settlements(limit: std::time::Duration) -> bool {
    let runtime = tokio::runtime::Handle::current().id();
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let notified = RECEIPTS_IDLE.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if pending_receipts(runtime) == 0 {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return pending_receipts(runtime) == 0;
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Fit a request to ITS window from the same canonical turn, BEFORE decorations
/// (`extra` tokens) are attached: keep the wanted output reservation when the
/// request fits with it; otherwise reserve at most a quarter of the window for
/// output and drop the oldest whole prompt-led exchanges (tool pairs are never
/// split, the latest user prompt is never dropped) until the rest fits. Returns
/// the messages, the output reservation and whether history was dropped. If
/// nothing fits, the largest cut is returned and the caller refuses.
pub(super) fn fit_destination(
    mut messages: Vec<Message>,
    probe: &CompletionOptions,
    window: u32,
    wanted: u32,
    extra: usize,
) -> (Vec<Message>, u32, bool) {
    let window = window as usize;
    if estimated_request_tokens(&messages, probe) + extra + wanted as usize <= window {
        return (messages, wanted, false);
    }
    let reserve = wanted.min(window as u32 / 4);
    let budget = window.saturating_sub(reserve as usize + extra);
    if estimated_request_tokens(&messages, probe) <= budget {
        return (messages, reserve, false);
    }
    let starts_exchange = |m: &Message| m.role == MessageRole::User && m.tool_results.is_empty();
    let mut trimmed = false;
    if let Some(last) = messages.iter().rposition(starts_exchange) {
        let mut chosen = None;
        for index in (1..=last).filter(|&i| starts_exchange(&messages[i])) {
            chosen = Some(index);
            if estimated_request_tokens(&messages[index..], probe) <= budget {
                break;
            }
        }
        if let Some(index) = chosen {
            // Required context carried on the first dropped user message (plan
            // reminder, carryover) moves to the first surviving one.
            let carried = messages[..index]
                .iter()
                .find(|m| m.role == MessageRole::User)
                .and_then(|m| m.context_prefix.clone());
            messages.drain(..index);
            if let (Some(prefix), Some(first)) = (carried, messages.first_mut())
                && first.role == MessageRole::User
            {
                first.context_prefix = Some(match first.context_prefix.take() {
                    Some(own) => format!("{prefix}\n\n{own}"),
                    None => prefix,
                });
            }
            trimmed = true;
        }
    }
    (messages, reserve, trimmed)
}

fn unix_nanos_now() -> Option<u64> {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(since_epoch.as_nanos())
        .ok()
        .filter(|nanos| *nanos > 0)
}

/// Classify one provider operation exactly once (AC2).
fn classify_outcome<E>(
    call: &Result<Result<bool, E>, Interruption>,
    boundary: Option<Interruption>,
    received_turn_complete: bool,
    forwarded_error: bool,
    stop_reason: &StopReason,
) -> OperationOutcome {
    if forwarded_error || matches!(call, Ok(Err(_))) {
        return OperationOutcome::ProviderError;
    }
    match call {
        Err(Interruption::Cancelled) => OperationOutcome::Cancelled,
        Err(Interruption::Deadline) => OperationOutcome::Deadline,
        // The per-chunk boundary check records the cause it observed at that
        // exact moment; a later token read could name a different cause.
        Ok(Ok(false)) => match boundary {
            Some(Interruption::Cancelled) => OperationOutcome::Cancelled,
            _ => OperationOutcome::Deadline,
        },
        Ok(Ok(true)) if !received_turn_complete => OperationOutcome::Incomplete,
        Ok(Ok(true)) if *stop_reason == StopReason::Cancelled => OperationOutcome::Cancelled,
        Ok(Ok(true)) => OperationOutcome::Ok,
        Ok(Err(_)) => OperationOutcome::ProviderError,
    }
}

#[cfg(feature = "session-visit")]
fn strip_provider_task_frame(tool_name: &str, content: &mut String) {
    if tool_name == "task"
        && let Some((_, original)) = crate::domain::models::worker_report::split(content)
    {
        let header_len = content.len() - original.len();
        drop(content.drain(..header_len));
    }
}

/// Story 19.1 A3 — the ONE infrastructure site that populates a completed
/// Write's display diff. Reads the pre-write snapshot back through
/// [`StoragePort::read_snapshot`] (the adapter snapshotted the original in
/// `execute_write`) and diffs it against the new content from the tool
/// *input*; the provider-facing `ToolResult.content` is never touched (A5 —
/// the model's bytes are identical).
///
/// Code review (Decision 1, Crew unanimous 4/4) kept this read-back rather
/// than computing in the adapter: `execute_write` returns `ToolResult`, which
/// is pinned to three fields, so it has no legitimate carrier for a UI-only
/// value. The repairs the review did require are all here:
///
/// - `path` is the ADAPTER-RESOLVED absolute path, not the raw model string.
///   The adapter snapshots `workspace_path.join(file_path)`, so re-deriving
///   from the raw path against the process CWD silently missed whenever the
///   two roots differ (correct before only because `startup.rs` happens to
///   set `workspace_path = current_dir()`).
/// - Every failure returns its OWN reason. Previously a snapshot read error
///   rendered "no active checkpoint", which was simply false.
/// - `already_written` names paths an earlier Write in this same batch
///   already snapshotted. Snapshots are first-write-wins per
///   `(checkpoint, path)`, so a second write's read-back would return the
///   pre-FIRST-write content and misattribute both writes to this one call.
/// - The diff is elided and capped HERE, so the journal and the persisted
///   conversation never carry an unbounded diff.
pub async fn write_display_diff(
    storage: &dyn StoragePort,
    conversation_id: &str,
    checkpoint: CheckpointId,
    request: &crate::domain::models::ToolCallRequest,
    workspace_path: Option<&std::path::Path>,
    already_written: &std::collections::HashSet<std::path::PathBuf>,
) -> WriteDiffState {
    if !matches!(request.tool_name.as_str(), "Write" | "write") {
        return WriteDiffState::NotAWrite;
    }
    let (Some(path), Some(new_content)) = (
        request.input.get("file_path").and_then(|v| v.as_str()),
        request.input.get("content").and_then(|v| v.as_str()),
    ) else {
        // A Write whose input we cannot read is not a Write we can render;
        // fall back to the result text rather than invent a diff.
        return WriteDiffState::NotAWrite;
    };
    let Some(resolved) = resolve_write_path(workspace_path, path) else {
        // Relative path and no known workspace root: the key cannot be
        // reproduced, and guessing against the CWD is the bug we just fixed.
        return WriteDiffState::NotCaptured {
            reason: NotCapturedReason::SnapshotUnavailable,
        };
    };
    if already_written.contains(&resolved) {
        return WriteDiffState::NotCaptured {
            reason: NotCapturedReason::SupersededInBatch,
        };
    }
    // CheckpointId(0) is the sentinel `run_turn` falls through with when
    // checkpoint creation failed — no snapshot can exist under it.
    if checkpoint.0 == 0 {
        return WriteDiffState::NotCaptured {
            reason: NotCapturedReason::NoActiveCheckpoint,
        };
    }
    match storage
        .read_snapshot(conversation_id, checkpoint, &resolved)
        .await
    {
        Ok(Some(original)) => WriteDiffState::from_original(&original, new_content),
        Ok(None) => WriteDiffState::NotCaptured {
            reason: NotCapturedReason::SnapshotUnavailable,
        },
        Err(e) => {
            tracing::warn!("read_snapshot failed for {}: {}", resolved.display(), e);
            WriteDiffState::NotCaptured {
                reason: NotCapturedReason::SnapshotReadFailed,
            }
        }
    }
}

/// Resolve a Write's `file_path` exactly as `execute_write` does, so the
/// snapshot key derived on the write path and the one derived on the read
/// path cannot disagree. `None` when the path is relative and no workspace
/// root is available — the caller must then decline rather than guess.
pub fn resolve_write_path(
    workspace_path: Option<&std::path::Path>,
    file_path: &str,
) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(file_path);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        workspace_path.map(|ws| ws.join(p))
    }
}

#[cfg(any(test, feature = "test-instrumentation"))]
pub static RUN_TURN_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A checkpoint failure that means the captured history is stale or its store is not in a
/// state to rest tool effects on (as opposed to an ordinary I/O failure).
fn checkpoint_refused(error: &crate::domain::errors::StorageError) -> bool {
    use crate::domain::errors::StorageError;
    matches!(
        error,
        StorageError::Stale(_) | StorageError::Indeterminate(_) | StorageError::PartialCommit(_)
    )
}

/// Retires the turn's not-yet-adopted tool-output references when the turn ends.
struct RetireProvisional {
    storage: Arc<dyn StoragePort>,
    conversation_id: String,
}

impl Drop for RetireProvisional {
    fn drop(&mut self) {
        self.storage
            .retire_provisional_tool_outputs(&self.conversation_id);
    }
}

/// Execute a turn with no local trace recording. Delegates to
/// [`run_turn_recorded`], so every existing caller keeps this signature.
pub async fn run_turn(
    provider: Arc<dyn StreamingProvider>,
    messages: Vec<Message>,
    options: CompletionOptions,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    security: Arc<dyn SecurityPort>,
    tools: Arc<dyn ToolSetPort>,
    tool_scheduler: Arc<ToolScheduler>,
    conversation_id: String,
    storage: Arc<dyn StoragePort>,
    conversation_snapshot: crate::domain::models::Conversation,
    activation_set: Option<crate::domain::models::SkillActivationSet>,
    agent_restriction: Option<crate::domain::models::AgentToolRestriction>,
    turn_cancel: CancellationToken,
    ledger: Arc<dyn UsageLedgerPort>,
    resolved: ResolvedModel,
    step_kind: Option<StepKind>,
    parent_ctx_tokens: u32,
    parent_trace: Option<crate::domain::models::TraceContext>,
    session_id: String,
    turn_origin: TurnOrigin,
    context_tainted: bool,
    skill_activator: Option<Arc<crate::adapters::skill_activation::SkillActivator>>,
    ask_execution: Option<AskExecution>,
) {
    run_turn_recorded(
        provider,
        messages,
        options,
        event_tx,
        security,
        tools,
        tool_scheduler,
        conversation_id,
        storage,
        conversation_snapshot,
        activation_set,
        agent_restriction,
        turn_cancel,
        ledger,
        resolved,
        step_kind,
        parent_ctx_tokens,
        parent_trace,
        session_id,
        turn_origin,
        context_tainted,
        skill_activator,
        ask_execution,
        None,
        TurnRoute::Single,
    )
    .await
}

/// [`run_turn`] plus an optional local span recorder (Story 23.8 AC2). `None`
/// does no trace work at all.
///
/// Story 23.2b: when the turn's scheduler carries an operator hook runner, every owned hook
/// process is stopped and joined before the turn returns, so no terminal, interruption or
/// deadline is observed while a check of this turn is still running. A runner that cannot prove
/// its cleanup makes the turn a failure, never a quiet success.
pub async fn run_turn_recorded(
    provider: Arc<dyn StreamingProvider>,
    messages: Vec<Message>,
    options: CompletionOptions,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    security: Arc<dyn SecurityPort>,
    tools: Arc<dyn ToolSetPort>,
    tool_scheduler: Arc<ToolScheduler>,
    conversation_id: String,
    storage: Arc<dyn StoragePort>,
    conversation_snapshot: crate::domain::models::Conversation,
    activation_set: Option<crate::domain::models::SkillActivationSet>,
    agent_restriction: Option<crate::domain::models::AgentToolRestriction>,
    turn_cancel: CancellationToken,
    ledger: Arc<dyn UsageLedgerPort>,
    resolved: ResolvedModel,
    step_kind: Option<StepKind>,
    parent_ctx_tokens: u32,
    parent_trace: Option<crate::domain::models::TraceContext>,
    session_id: String,
    turn_origin: TurnOrigin,
    context_tainted: bool,
    skill_activator: Option<Arc<crate::adapters::skill_activation::SkillActivator>>,
    ask_execution: Option<AskExecution>,
    recording: Option<TraceRecorder>,
    failover: TurnRoute,
) {
    let hooks = match HOOKS.try_with(Clone::clone) {
        Ok(HookScope::Active(hooks)) => Some(hooks),
        Ok(HookScope::Refused(reason)) => {
            #[rustfmt::skip]
            let _ = event_tx.send(AppEvent::SystemNotice { conversation_id: Some(conversation_id.clone()), level: NoticeLevel::Error, message: format!("{reason}; the turn was not started.") }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b 2br AC1 — the turn producer's own channel carries its single hook-registration refusal; no provider request was made
            return;
        }
        Err(_) => None,
    };
    let notices = event_tx.clone();
    let notice_conversation = conversation_id.clone();
    // Story 24.3: one durable work record per admitted turn, when the host scoped a record scope
    // around it and the store keeps one. Never alters the turn.
    let work = super::work_record::WORK_SCOPE
        .try_with(Clone::clone)
        .ok()
        .filter(|scope| scope.enabled)
        .and_then(|scope| {
            storage.work_records().map(|port| {
                super::work_record::TaskRecorder::new(
                    scope,
                    port,
                    conversation_id.clone(),
                    event_tx.clone(),
                )
            })
        });
    let mut work_guard = super::work_record::WorkGuard::new(work.clone());
    let finish_cancel = turn_cancel.clone();
    let finish_ledger = Arc::clone(&ledger);
    let finish_session = session_id.clone();
    // Boxed: with the work record and the conversation seam this future is large enough
    // that holding it inline overflows a debug worker stack on a real daemon turn.
    let body = Box::pin(run_turn_body(
        provider,
        messages,
        options,
        event_tx,
        security,
        tools,
        tool_scheduler,
        conversation_id,
        storage,
        conversation_snapshot,
        activation_set,
        agent_restriction,
        turn_cancel,
        ledger,
        resolved,
        step_kind,
        parent_ctx_tokens,
        parent_trace,
        session_id,
        turn_origin,
        context_tainted,
        skill_activator,
        ask_execution,
        recording,
        failover,
        hooks.clone(),
        work.clone(),
    ));
    match &work {
        Some(work) => {
            let events: Arc<dyn crate::domain::ports::WorkEvents> = work.clone();
            crate::domain::ports::WORK_EVENTS.scope(events, body).await
        }
        None => body.await,
    }
    let unsettled = match hooks {
        Some(hooks) => hooks.runner().stop_and_join().await.err(),
        None => None,
    };
    // Story 24.3: the final completion reaches the surface only once `end` is durable (or its
    // failure was reported), so a reader that saw the terminal sees the finished record.
    if let Some(work) = &work {
        work.finish(
            finish_cancel.is_cancelled(),
            &finish_session,
            finish_ledger.as_ref(),
        )
        .await;
        work.release_final();
    }
    work_guard.disarm();
    if let Some(unsettled) = unsettled {
        let _ = notices.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b AC6 — the turn producer's own channel carries its single hook-cleanup failure notice
            conversation_id: Some(notice_conversation),
            level: NoticeLevel::Error,
            message: format!(
                "{} hook check(s) could not be proved stopped; the turn is not reported as completed.",
                unsettled.outstanding
            ),
        });
    }
}

/// Release a provider terminal: a recorded task holds its final (non-`ToolUse`) completion until
/// the work record's `end` is durable; every other event passes straight through.
fn publish_terminal(
    work: &Option<Arc<super::work_record::TaskRecorder>>,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    event: AppEvent,
) {
    match work {
        Some(work) => work.publish_terminal(event),
        None => {
            #[rustfmt::skip]
            let _ = event_tx.send(event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: adapter-completion-audit AC1 — the turn producer's own channel releases the held provider terminal
        }
    }
}

async fn run_turn_body(
    provider: Arc<dyn StreamingProvider>,
    mut messages: Vec<Message>,
    mut options: CompletionOptions,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    security: Arc<dyn SecurityPort>,
    tools: Arc<dyn ToolSetPort>,
    tool_scheduler: Arc<ToolScheduler>,
    conversation_id: String,
    storage: Arc<dyn StoragePort>,
    conversation_snapshot: crate::domain::models::Conversation,
    mut activation_set: Option<crate::domain::models::SkillActivationSet>,
    agent_restriction: Option<crate::domain::models::AgentToolRestriction>,
    turn_cancel: CancellationToken,
    ledger: Arc<dyn UsageLedgerPort>,
    resolved: ResolvedModel,
    step_kind: Option<StepKind>,
    parent_ctx_tokens: u32,
    parent_trace: Option<crate::domain::models::TraceContext>,
    session_id: String,
    turn_origin: TurnOrigin,
    // Whether this turn's assembled context already contains peer-origin
    // material (Story 18.4a, FR151).
    //
    // ⚑ THE BRIDGE THAT WAS MISSING. `TurnOrigin::provenance()` returns
    // `SelfOriginated` only for `RemotePeer`, and the sole mid-turn escalation
    // was a completed tool call whose name began `"a2a__"` — so a locally
    // initiated turn that assembled peer-sourced context dispatched destructive
    // tools as `UserOriginated` and the taint gate never fired. The bundle's
    // provenance and this turn's taint bit were not connected by anything.
    //
    // ⛔ Derived by the caller from `ContextBundle::has_peer_origin()`, which
    // recomputes from each entry's `ContextSource`. There is no field a peer
    // can set to clear it (17.1b's Vex rule).
    context_tainted: bool,
    // Live activation state is needed only when a model activates a skill
    // during this turn. The initial snapshot still owns prompt composition;
    // this handle refreshes scheduler enforcement between tool calls.
    skill_activator: Option<Arc<crate::adapters::skill_activation::SkillActivator>>,
    mut ask_execution: Option<AskExecution>,
    recording: Option<TraceRecorder>,
    failover: TurnRoute,
    hooks: Option<Arc<TurnHooks>>,
    work: Option<Arc<super::work_record::TaskRecorder>>,
) {
    if options.session_id.as_deref() != Some(conversation_id.as_str()) {
        options.session_id = Some(conversation_id.clone());
    }
    #[cfg(any(test, feature = "test-instrumentation"))]
    RUN_TURN_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let plan = match failover {
        TurnRoute::Single => None,
        TurnRoute::Failover(plan) => Some(plan),
        TurnRoute::Refused(message) => {
            // Nothing was sent anywhere: the route could not be honoured.
            send_failover_notice(&event_tx, &conversation_id, NoticeLevel::Error, message);
            return;
        }
    };
    // A capped turn whose route has an entry/model pair with no unambiguous
    // tariff cannot enforce the money limit at that admission: refuse it whole,
    // before any request, with a body-free notice.
    if let (Some(plan), Some(execution)) = (&plan, &ask_execution)
        && plan.targets().iter().any(|planned| {
            execution.tariff_refused(&planned.target.provider, &planned.target.model)
        })
    {
        send_failover_notice(
            &event_tx,
            &conversation_id,
            NoticeLevel::Error,
            format!(
                "{}: a candidate has no unambiguous tariff (no price, or its model id is shared with another provider entry), so the spend limit cannot be enforced.",
                crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
            ),
        );
        return;
    }
    // Persist the conversation before the first API call so that
    // `create_checkpoint` (called when the API returns tool_use) can load it
    // from storage. Without this, the first tool call in a new conversation
    // fails checkpoint creation — snapshots get the sentinel CheckpointId(0)
    // and are never revertible.
    // Provisional tool-output references live only as long as this turn, whichever way it
    // ends (completion, failure, cancellation, abort).
    let _retire = RetireProvisional {
        storage: Arc::clone(&storage),
        conversation_id: conversation_id.clone(),
    };
    // The daemon keeps one conversation, and a channel turn writes into it: an operator turn
    // that replays a row another surface wrote is answered by no standing grant. Only the
    // grants: nothing about the turn is tainted, so its hooks run as before.
    let history_bars_grants = conversation_snapshot.messages.iter().any(|row| {
        row.role == crate::domain::models::MessageRole::User
            && row.origin != crate::domain::models::ChannelKind::Terminal
    });
    let pre_turn_save = storage.save_conversation(&conversation_snapshot);
    let saved = if let Some(execution) = &mut ask_execution {
        if execution.stopped_before_work() {
            return;
        }
        match interruptible(execution.deadline(), Some(&turn_cancel), pre_turn_save).await {
            Ok(result) => result,
            Err(_) => {
                execution.stopped_before_work();
                return;
            }
        }
    } else {
        pre_turn_save.await
    };
    if let Err(e) = saved {
        tracing::warn!(
            "Pre-turn conversation save failed — checkpoint creation may fail: {}",
            e
        );
        // An intended durable session that could not be persisted: its tool output is
        // withheld, never inlined as if the invocation were nonpersisting.
        storage.note_persistence_refused(&conversation_id);
    } else {
        // Crash backstop: every surface settles its own turn at its final save outcome (Story
        // 23.3r), so only what a process killed before that point left is deleted now.
        if let Err(e) = storage.recover_tool_outputs(&conversation_id).await {
            tracing::warn!("Pre-turn tool-output recovery could not settle: {e}");
        }
    }
    storage.begin_tool_output_turn(&conversation_id).await;
    // Story 23.2a: the operator's end-of-turn check, present only when the host scoped a hook
    // runner around this turn and the operator registered an `on_stop` check. With none, the
    // turn below is byte-for-byte the ordinary one.
    let stop_hooks: Option<Arc<TurnHooks>> = hooks
        .as_ref()
        .filter(|hooks| hooks.is_registered(crate::domain::models::hooks::HookPhase::OnStop))
        .cloned();
    // The one repair a failed assertion may buy per original turn (Story 23.2b).
    let mut repaired = false;
    let mut iteration = 0;
    // One monotonically advancing cursor per turn: a switch stays selected for
    // every later operation of this turn and is never carried to another turn.
    let mut cursor = 0usize;
    // The host's owner facts for this turn: only a turn the interactive host of a writable tab
    // started under its own origin can describe an owned call.
    let owned_turn = OWNED_TURN.try_with(Clone::clone).ok().filter(|_| {
        matches!(
            turn_origin,
            TurnOrigin::Interactive | TurnOrigin::LocalSession { .. }
        )
    });
    // The wake of the operator's own background task, on a lineage no restricted turn started
    // work in. Its standing grants answer it for as long as nothing foreign enters the turn.
    let own_wake_lineage = match (&turn_origin, owned_turn.as_ref().map(|scope| &scope.origin)) {
        (TurnOrigin::LocalSession { principal }, Some(WorkOrigin::Result(Some(lineage))))
            if principal.is_owned() =>
        {
            Some(lineage.clone())
        }
        _ => None,
    };
    // What a host that starts no background work tells the model that asks for it.
    let host_refusal: &'static str = if ask_execution.is_some() {
        "ask is one-shot"
    } else if matches!(turn_origin, TurnOrigin::Acp { .. }) {
        "ACP requires client prompts"
    } else {
        "background tasks start only from an operator turn in a writable interactive session"
    };
    // Irreversible: set when this turn has delivered any model fragment (and so
    // issued any tool effect). A switch never follows it; it is not reset when a
    // tool result starts the next iteration.
    let mut latched = false;
    // Set when a conversation block rode a request of this turn: like `latched` it ends any
    // switch, but the notice says what happened (a message was attached), not that output did.
    let mut block_carried = false;
    // A switch's replacement attempt joins the failed attempt's owning trace.
    let mut carried_trace: Option<[u8; 16]> = None;
    // The next loop pass re-admits after a switch instead of starting a new
    // tool iteration.
    let mut switching = false;
    let mut pending_switch_notice: Option<String> = None;
    // Once remote content enters this turn's context, every later destructive
    // dispatch is self-originated even when the turn itself began interactively.
    //
    // ⚑ Two sources, ⛔ never one (Story 18.4a): the turn's own route, and the
    // assembled context it was handed. Before this story the comment above
    // claimed the broader property while only the route half was wired, so a
    // locally initiated turn carrying peer context dispatched as
    // `UserOriginated` and FR151's *"peer context is read, never a silent
    // driver of a destructive action"* was false.
    //
    // `foreign_taint` is the part of it that came from material the operator did not write:
    // the route of the operator's own wake is self-originated for the taint gate, but it is
    // not foreign. Approvals follow `foreign_taint`.
    let route_taint = turn_origin.provenance() == ProvenanceTag::SelfOriginated;
    let mut foreign_taint = context_tainted || (route_taint && own_wake_lineage.is_none());
    // What taints a room's turn apart from the room's own text: the context it was handed and
    // anything that enters later. The room fallback lifts the route's restriction for one call
    // and nothing in this (Story 28.5); only a room's turn reads it.
    let room_turn = matches!(turn_origin, TurnOrigin::Room { .. });
    let mut apart_from_route = room_turn && context_tainted;
    let mut context_tainted = context_tainted || route_taint;
    // The wake of the operator's own task is the one turn that starts clean by itself, so it is
    // the one that must read what its history already holds: a page fetched or a block
    // delivered earlier is in this request. Every other turn keeps its own rule.
    if own_wake_lineage.is_some()
        && !foreign_taint
        && crate::domain::models::tool_output::rows_hold_foreign_material(&messages)
    {
        foreign_taint = true;
        context_tainted = true;
    }
    // A room's body that is still in the replayed rows (typed turn, goal loop, any turn after the
    // one that read it) makes this turn foreign too, until the result has left the history.
    if room_turn
        && !apart_from_route
        && (crate::domain::models::tool_output::rows_hold_room_read(&messages)
            || crate::domain::models::tool_output::rows_hold_foreign_material(&messages))
    {
        apart_from_route = true;
    }
    // The one block of the room's own wake is its origin; any further block that a request of
    // the same turn takes is not (a peer, session or team delivery).
    let mut room_blocks_taken = 0_u32;
    if !foreign_taint && crate::domain::models::tool_output::rows_hold_room_read(&messages) {
        foreign_taint = true;
        context_tainted = true;
    }
    if room_turn && !apart_from_route && storage.tool_output_threshold().is_some() {
        apart_from_route = crate::domain::services::tool_output_offload::history_taints_context(
            storage.as_ref(),
            &conversation_id,
            &messages,
        )
        .await;
    }
    // Rows replayed to the provider may carry references whose producers were tainted; the
    // receipts in the trusted store, not the row text, say so (Epic 23 R5).
    if !foreign_taint && storage.tool_output_threshold().is_some() {
        foreign_taint = crate::domain::services::tool_output_offload::history_taints_context(
            storage.as_ref(),
            &conversation_id,
            &messages,
        )
        .await;
        context_tainted |= foreign_taint;
    }
    // Local steering belongs only to the outermost turn of a scoped producer task.
    let steering = super::tui_turn_lifecycle::STEERING
        .try_with(Clone::clone)
        .ok()
        .filter(|mailbox| ask_execution.is_none() && mailbox.claim(&conversation_id));
    // Peer conversation delivery (Story 26.3) is the same outermost turn's, a separate
    // seam: the steering slot above, its consent and its text are untouched.
    let conversation = super::tui_turn_lifecycle::CONVERSATION
        .try_with(Clone::clone)
        .ok()
        .filter(|_| ask_execution.is_none());
    // Story 24.3: the task's `begin` frame is durable before the first provider request.
    if let Some(work) = &work {
        work.begin(super::work_record::BeginInfo {
            provider: plan.as_ref().map_or_else(
                || provider.provider_id(),
                |plan| plan.targets()[0].provider.provider_id(),
            ),
            model: options.model.clone(),
            tier: resolved.tier.into(),
            mode: security.current_mode(),
            hooks_installed: hooks.is_some(),
        })
        .await;
    }
    loop {
        // Story 21.2 A4 (integrator-authorized): a cancelled turn must not start
        // another provider call. A tool that returns an error on cancellation
        // otherwise lets the loop continue and finish a turn reported Interrupted.
        // Like every other early exit, it closes the turn with a Cancelled
        // terminal (no await before `return`, so an abort cannot double it).
        if ask_execution.is_none() && iteration > 0 && turn_cancel.is_cancelled() {
            publish_terminal(
                &work,
                &event_tx,
                AppEvent::ProviderChunk {
                    conversation_id: conversation_id.clone(),
                    chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
                },
            );
            return;
        }
        let after_switch = std::mem::take(&mut switching);
        if !after_switch {
            iteration += 1;
        }
        let _conversation_step = conversation
            .as_ref()
            .map(super::tui_turn_lifecycle::ConversationStep::begin);
        if iteration > MAX_TOOL_ITERATIONS {
            if let Some(execution) = &mut ask_execution {
                if execution.stopped_before_work() || turn_cancel.is_cancelled() {
                    return;
                }
            }
            if let Some(work) = &work {
                work.note_iteration_cap();
            }
            tracing::warn!(
                "Tool execution loop exceeded {} iterations — terminating",
                MAX_TOOL_ITERATIONS
            );
            let _ = event_tx.send(AppEvent::ProviderChunk {
                conversation_id: conversation_id.clone(),
                chunk: StreamChunk::Error {
                    content: format!(
                        "Tool execution loop exceeded {} iterations",
                        MAX_TOOL_ITERATIONS
                    ),
                },
            });
            publish_terminal(
                &work,
                &event_tx,
                AppEvent::ProviderChunk {
                    conversation_id: conversation_id.clone(),
                    chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
                },
            );
            return;
        }
        if let Some(execution) = &mut ask_execution {
            if !execution.may_admit(ledger.as_ref(), &turn_cancel).await {
                return;
            }
        }
        // Queued steering joins this request alone; it is taken BEFORE the fit
        // check so the check measures what will actually be sent.
        let mut steer_text: Option<String> = None;
        if let Some(mailbox) = steering.as_ref()
            && !turn_cancel.is_cancelled()
            && messages
                .last()
                .is_some_and(|m| m.role == MessageRole::User && !m.tool_results.is_empty())
        {
            steer_text = mailbox.take();
        }
        // A conversation block joins this request alone, after the step result, and only
        // when the destination adapter can prove acceptance of the exact request.
        let mut injection: Option<super::tui_turn_lifecycle::TakenBlock> = None;
        // Work the scheduler staged for a turn it started itself rides that turn's first
        // request, on its trailing user message; everything else only after a step result.
        let staged_wake = conversation.as_ref().is_some_and(|hook| hook.staged());
        if let Some(hook) = conversation.as_ref()
            && !turn_cancel.is_cancelled()
            && messages.last().is_some_and(|m| {
                m.role == MessageRole::User && (!m.tool_results.is_empty() || staged_wake)
            })
        {
            let destination = match &plan {
                Some(plan) => &plan.targets()[cursor].provider,
                None => &provider,
            };
            injection = hook
                .take(crate::adapters::provider::request_evidence::supports(
                    destination,
                ))
                .map(|taken| super::tui_turn_lifecycle::TakenBlock::new(hook, taken));
            // A peer's text is about to enter this turn's context: from here on every
            // tool call the turn makes is self-originated, even when the turn began
            // interactively, and it stays so for the rest of the turn. Set before any
            // response of this request can dispatch a tool (never merely labelled).
            if let Some(taken) = &injection {
                context_tainted = true;
                foreign_taint |= !taken.own_results();
                // A room's own block is the room's origin; text another delivery brings is not.
                if room_turn {
                    room_blocks_taken += 1;
                    apart_from_route |= room_blocks_taken > 1 && !taken.own_results();
                } else {
                    apart_from_route |= !taken.own_results();
                }
            }
        }
        let extra_tokens = steer_text
            .as_ref()
            .map_or(0, |text| text.len().div_ceil(4) + 1)
            + injection.as_ref().map_or(0, |taken| taken.tokens());
        // A continuation to the current destination (after a tool result was
        // appended) passes ITS fit check again before it is admitted.
        if !after_switch
            && iteration > 1
            && let Some(plan) = &plan
            && let Some(window) = plan.targets()[cursor].context_window
        {
            let (fitted, reserve, _) = fit_destination(
                std::mem::take(&mut messages),
                &options,
                window,
                options.max_tokens,
                extra_tokens,
            );
            messages = fitted;
            options.max_tokens = reserve;
            if estimated_request_tokens(&messages, &options) + extra_tokens + reserve as usize
                > window as usize
            {
                send_failover_notice(
                    &event_tx,
                    &conversation_id,
                    NoticeLevel::Error,
                    format!(
                        "{}: the request no longer fits the context window of the current model.",
                        crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
                    ),
                );
                if let Some(mailbox) = steering.as_ref()
                    && steer_text.take().is_some()
                {
                    mailbox.unsent();
                }
                return;
            }
        }
        // Steering is taken only at provider-call admission and joins this request
        // alone (after any tool results); canonical history never holds it, so it
        // is never replayed or resent.
        let limited = ask_execution.is_some();
        let deadline = ask_execution.as_ref().and_then(AskExecution::deadline);
        let mut admitted = false;
        let mut received_turn_complete = false;
        let mut forwarded_error = false;
        // The cause observed at the per-chunk boundary, cached at that moment.
        let mut boundary: Option<Interruption> = None;
        let mut stop_reason = StopReason::EndTurn;
        let mut tool_calls: Vec<ToolCallInfo> = Vec::new();
        let mut accumulated_text = String::new();
        let mut accumulated_thinking = String::new();
        // Story 20.1d1b: provider replay items ride the in-turn assistant
        // message; the stream emits them only after a terminal event.
        let mut accumulated_replay = Vec::new();
        let mut display_usage: Option<UsageInfo> = None;
        let mut attempt_proof = AttemptProof::Unproved;
        // For limited calls, hold the exact sum of abandoned attempts. For
        // other callers the old amount omits retries; only known zero fits.
        // Err means incomplete, unrepresentable, or omitted spend.
        let mut prior_attempt_usage: Result<Option<UsageInfo>, ()> = Ok(None);
        let mut span = SpanGuard::new(recording.as_ref(), &session_id)
            .with_trace(if plan.is_some() { carried_trace } else { None });
        // A routed turn's terminal chunk is released only after the operation's
        // receipt settled: a failed append never follows a published success.
        let mut held_terminal: Option<StreamChunk> = None;
        // One absolute deadline for the stream's tail after its TurnComplete.
        let mut drain_deadline: Option<tokio::time::Instant> = None;
        let mut drain_expired = false;
        // Model text, reasoning, a tool call or a replay item delivered by this
        // attempt: the irreversible no-replay bit of the whole turn is set from it.
        let mut fragment_seen = false;
        // This attempt's own provider handle: the pinned candidate under a route,
        // otherwise the router exactly as before. Never the active selection.
        let dispatch: Arc<dyn StreamingProvider> = match &plan {
            Some(plan) => Arc::clone(&plan.targets()[cursor].provider),
            None => Arc::clone(&provider),
        };
        // Sampled at the concrete dispatch this attempt's response (and so its tool calls)
        // belongs to; the route of a later attempt or selection is never read back.
        let parent_route = owned_turn
            .as_ref()
            .map(|_| sample_parent_route(&dispatch, &options.model));
        let mut unsettled = UnsettledReceipt::new(
            Arc::clone(&ledger),
            UsageLedgerEntry {
                child: None,
                timestamp_ms: 0,
                session_id: session_id.clone(),
                conversation_id: conversation_id.clone(),
                provider_id: dispatch.provider_id(),
                model: options.model.clone(),
                tier: resolved.tier,
                step_kind,
                escalation_reason: resolved.escalation_reason,
                usage: TokenUsage {
                    tokens_in: 0,
                    tokens_out: 0,
                    parent_ctx: parent_ctx_tokens,
                    cache_creation_tokens: None,
                    cache_read_tokens: None,
                    reasoning_tokens: None,
                },
                provenance: Some(UsageProvenance::Unknown),
            },
        );
        let mut call_messages = messages.clone();
        let call_options = options.clone();
        let mut cap_refused = false;
        let provider_call = crate::adapters::provider::NO_AMBIGUOUS_RESEND.scope(
            plan.is_some()
                || limited
                || injection.is_some()
                // A capped parent funds one send: a possibly billed one is never sent again.
                || DAILY_FUNDING.try_with(|_| ()).is_ok(),
            async {
                if let Some(execution) = &mut ask_execution {
                    execution.mark_admitted();
                }
                admitted = true;
                // A capped daemon holds this request's worst case before it is sent, and a
                // request the cap refuses is never made: no row, no span, nothing sent. This is
                // first, before the peer block's authority is decided again below: nothing that
                // can wait may sit between that decision and the provider open.
                if let Ok(funding) = DAILY_FUNDING.try_with(Arc::clone) {
                    let mut proto = Box::new(
                        unsettled
                            .entry
                            .clone()
                            .expect("the receipt template is present until its settlement"),
                    );
                    proto.timestamp_ms = chrono::Utc::now().timestamp_millis();
                    // Priced by the entry that serves it, never by the router in front of it.
                    proto.provider_id = super::room_dispatch::serving_id(dispatch.as_ref());
                    // Boxed: this future is awaited inside the turn's already large one. The
                    // steering text and the peer block are still to join: their size is
                    // `extra_tokens`.
                    match Box::pin(
                        funding.admit(
                            proto,
                            ((estimated_request_tokens(&call_messages, &call_options)
                                + extra_tokens) as u64)
                                .saturating_mul(3),
                            u64::from(call_options.max_tokens),
                        ),
                    )
                    .await
                    {
                        Ok(grant) => unsettled.daily = grant,
                        Err(stop) => {
                            cap_refused = true;
                            // Taken from the mailbox and never sent: said so, never silent.
                            if let Some(mailbox) = steering.as_ref()
                                && steer_text.take().is_some()
                            {
                                mailbox.unsent();
                            }
                            return Err(crate::domain::errors::ProviderError::RoomRefused(
                                stop.words(),
                            ));
                        }
                    }
                }
                // Steering rides the trailing tool-result user message so the
                // continuation stays in the same provider turn; any other tail leaves
                // it pending for a later admission.
                if let Some(mailbox) = steering.as_ref()
                    && !turn_cancel.is_cancelled()
                    && call_messages
                        .last()
                        .is_some_and(|m| m.role == MessageRole::User && !m.tool_results.is_empty())
                    && let Some(text) = steer_text.take()
                    && let Some(tail) = call_messages.last_mut()
                {
                    if tail.content.is_empty() {
                        tail.content = text;
                    } else {
                        tail.content.push_str("\n\n");
                        tail.content.push_str(&text);
                    }
                    mailbox.sent();
                }
                // Taken but not applied (cancelled before dispatch): settled, never silent.
                if let Some(mailbox) = steering.as_ref()
                    && steer_text.take().is_some()
                {
                    mailbox.unsent();
                }
                // The last decision before the block goes anywhere: the authority it was
                // admitted under is decided again now, with nothing but this request's
                // assembly between this and the provider open. A block that no longer
                // stands is dropped (its items are already settled as revoked).
                if let Some(taken) = injection.as_ref()
                    && !turn_cancel.is_cancelled()
                    && !taken.confirmed().await
                {
                    drop(injection.take());
                }
                // The conversation block rides this request alone; the sink watches the
                // adapter's own evidence for it and reports the final witness when the
                // call ends, however it ends. Nothing here proves admission.
                let mut carried: Option<super::tui_turn_lifecycle::CarriedRequest> = None;
                if let Some(taken) = injection.as_mut()
                    && !turn_cancel.is_cancelled()
                    && let Some(tail) = call_messages.last_mut().filter(|m| {
                        m.role == MessageRole::User && (!m.tool_results.is_empty() || staged_wake)
                    })
                {
                    carried = taken.onto_request(tail);
                }
                // A carried block is delivered input, like a fragment the model produced: it was
                // judged against this destination's evidence and settled by this request. No
                // replacement destination may be sent it, or sent the turn without it.
                if carried.is_some() {
                    block_carried = true;
                }
                // A wake's block is the input of the whole turn: the working history keeps it
                // on the wake's own row, so every later request of this turn (after a tool
                // call) carries it again. It is the turn's copy only; the stored transcript
                // shows it as its own labelled row and later turns carry the handle.
                if carried.is_some()
                    && staged_wake
                    && let (Some(sent), Some(row)) = (call_messages.last(), messages.last_mut())
                {
                    row.content.clone_from(&sent.content);
                }
                // Not applied (cancelled before dispatch): dropped here, reported unsent.
                drop(injection.take());
                unsettled.armed = true;
                if let Some(work) = &work {
                    work.call_admitted(security.current_mode());
                }
                if let Some(message) = pending_switch_notice.take() {
                    send_failover_notice(
                        &event_tx,
                        &conversation_id,
                        NoticeLevel::Advisory,
                        message,
                    );
                }
                span.start();
                // A turn started from a room is admitted against the room's allowance at the
                // one place the stream is opened (Story 28.6); outside a room this is the
                // plain call.
                let opened =
                    super::room_dispatch::open(dispatch.as_ref(), call_messages, call_options);
                let stream = match &carried {
                    Some(carried) => {
                        crate::adapters::provider::request_evidence::scope(carried.sink(), opened)
                            .await?
                    }
                    None => opened.await?,
                };
                futures::pin_mut!(stream);
                loop {
                    // A continuously ready stream need not yield to the outer
                    // select; keep checking at the per-chunk boundary, too.
                    if limited {
                        let cause = if turn_cancel.is_cancelled() {
                            Some(Interruption::Cancelled)
                        } else if deadline_elapsed(deadline) {
                            Some(Interruption::Deadline)
                        } else {
                            None
                        };
                        if cause.is_some() {
                            boundary = cause;
                            return Ok(false);
                        }
                    }
                    // Every provider terminal is held until the stream has closed (or its
                    // grace has run out): an error after it makes the whole response a failure.
                    let next = if received_turn_complete {
                        let drain_by = *drain_deadline
                            .get_or_insert_with(|| tokio::time::Instant::now() + TERMINAL_GRACE);
                        match tokio::time::timeout_at(drain_by, stream.next()).await {
                            Ok(next) => next,
                            Err(_) => {
                                drain_expired = true;
                                return Ok::<_, crate::domain::errors::ProviderError>(true);
                            }
                        }
                    } else {
                        stream.next().await
                    };
                    let Some(chunk) = next else {
                        return Ok::<_, crate::domain::errors::ProviderError>(true);
                    };
                    // A routed turn never forwards raw provider failure text.
                    let chunk = match chunk {
                        StreamChunk::Error { .. } if plan.is_some() => StreamChunk::Error {
                            content: crate::domain::models::failover::SAFE_STREAM_ERROR.to_owned(),
                        },
                        other => other,
                    };
                    // The one admission gate for a provider's terminal: only the
                    // provider's own terminal record (or a runtime-inferred
                    // cancellation) ends a response. A decoder that hands over any
                    // other completion is a stream failure, never a finished reply.
                    let chunk = match chunk {
                        StreamChunk::TurnComplete {
                            explicit_terminal: false,
                            ref stop_reason,
                        } if *stop_reason != StopReason::Cancelled => StreamChunk::Error {
                            content: if plan.is_some() {
                                crate::domain::models::failover::SAFE_STREAM_ERROR.to_owned()
                            } else {
                                INFERRED_TERMINAL_ERROR.to_owned()
                            },
                        },
                        other => other,
                    };
                    match &chunk {
                        StreamChunk::TurnComplete {
                            stop_reason: sr, ..
                        } => {
                            received_turn_complete = true;
                            stop_reason = sr.clone();
                        }
                        StreamChunk::ToolUse { id, name, input } => {
                            fragment_seen = true;
                            tool_calls.push(ToolCallInfo {
                                id: id.clone(),
                                name: name.clone(),
                                input: input.clone(),
                                result: None,
                                started_at_ms: Some(now_ms()),
                                completed_at_ms: None,
                                status: None,
                                provider_id: None,
                            });
                        }
                        StreamChunk::Text { content, .. } => {
                            fragment_seen = true;
                            accumulated_text.push_str(content);
                        }
                        StreamChunk::Thinking { content, .. } => {
                            fragment_seen = true;
                            accumulated_thinking.push_str(content);
                        }
                        StreamChunk::ProviderReplay { item } => {
                            fragment_seen = true;
                            accumulated_replay.push(item.clone());
                        }
                        StreamChunk::Usage { usage, .. } => {
                            if usage.counters_observed {
                                attempt_proof = AttemptProof::Display;
                            } else if matches!(attempt_proof, AttemptProof::Display)
                                && let Some(previous) = display_usage.take()
                            {
                                attempt_proof = AttemptProof::Snapshot(previous);
                            }
                            display_usage = Some(usage.clone());
                        }
                        StreamChunk::AccountingUsage { usage } => {
                            if usage.counters_observed {
                                attempt_proof = AttemptProof::Snapshot(usage.clone());
                            }
                            continue; // Internal transport accounting is never an AppEvent.
                        }
                        StreamChunk::AccountingRetry { usage } => {
                            attempt_proof = AttemptProof::Unproved;
                            if limited {
                                display_usage = None;
                            }
                            let total = std::mem::replace(&mut prior_attempt_usage, Ok(None));
                            prior_attempt_usage = total.and_then(|total| {
                                let previous =
                                    usage.as_ref().filter(|u| u.counters_observed).ok_or(())?;
                                match total {
                                    Some(total) => checked_add_attempt_usage(&total, previous)
                                        .map(Some)
                                        .ok_or(()),
                                    None => Ok(Some(previous.clone())),
                                }
                            });
                            continue;
                        }
                        StreamChunk::Error { .. } => forwarded_error = true,
                        _ => {}
                    }
                    // Every provider terminal is held: a routed turn until its receipt settled,
                    // a gated turn until the operator's stop check has run, and any other until
                    // the stream closed without an error (an error after a terminal voids it).
                    // Only the runtime's own inferred cancellation passes straight through.
                    if matches!(
                        &chunk,
                        StreamChunk::TurnComplete {
                            explicit_terminal: true,
                            ..
                        }
                    ) {
                        held_terminal = Some(chunk);
                        continue;
                    }
                    // A provider's own non-explicit completion (a cancellation the transport
                    // reports) is a final too: it waits for the record like every other.
                    publish_terminal(
                        &work,
                        &event_tx,
                        AppEvent::ProviderChunk {
                            conversation_id: conversation_id.clone(),
                            chunk,
                        },
                    );
                }
            },
        );
        let call = if limited {
            interruptible(deadline, Some(&turn_cancel), provider_call).await
        } else {
            Ok(provider_call.await)
        };
        latched |= fragment_seen;
        // A plain turn (no route, no operator stop check) shows its terminal as soon as the
        // stream closed without an error, independent of the ledger write. An error anywhere
        // in the stream voids the terminal.
        // An operator-gated end of turn still waits for its stop check below.
        let gated = |chunk: &StreamChunk| {
            stop_hooks.is_some()
                && matches!(
                    chunk,
                    StreamChunk::TurnComplete { stop_reason: reason, .. }
                        if *reason == StopReason::EndTurn
                            || (repaired && *reason == StopReason::MaxTokens)
                )
        };
        if plan.is_none() {
            if let Some(terminal) = held_terminal
                .take_if(|held| !gated(held))
                .filter(|_| !forwarded_error)
            {
                if let (Some(work), StreamChunk::TurnComplete { stop_reason, .. }) =
                    (&work, &terminal)
                {
                    work.note_terminal(stop_reason.clone());
                }
                publish_terminal(
                    &work,
                    &event_tx,
                    AppEvent::ProviderChunk {
                        conversation_id: conversation_id.clone(),
                        chunk: terminal,
                    },
                );
            }
        }
        if drain_expired {
            // The tail was cut off: an earlier snapshot is not the call's final
            // usage, so nothing is proved and a capped run stops conservatively.
            attempt_proof = AttemptProof::Unproved;
        }
        if plan.is_some() && span.trace.is_some() {
            carried_trace = span.trace;
        }
        // The operation has resolved or been interrupted: measure it now,
        // before any ledger or tool work.
        if span.is_running() {
            span.freeze(classify_outcome(
                &call,
                boundary,
                received_turn_complete,
                forwarded_error,
                &stop_reason,
            ));
        }
        if !admitted {
            if let Some(execution) = &mut ask_execution {
                execution.stopped_before_work();
            }
            return;
        }

        let stream_closed = matches!(&call, Ok(Ok(true)));
        let open_failed = matches!(&call, Ok(Err(_)));
        let interrupted = !open_failed
            && (!stream_closed
                || !received_turn_complete
                || forwarded_error
                || stop_reason == StopReason::Cancelled);
        let amount = |usage: &UsageInfo| TokenUsage::from_usage(usage, parent_ctx_tokens);
        let (usage, observed) = if limited {
            let current = match &attempt_proof {
                AttemptProof::Unproved => None,
                AttemptProof::Display => display_usage.as_ref(),
                AttemptProof::Snapshot(usage) => Some(usage),
            };
            // Only the retry marker settles the previous attempt. The latest
            // proved current snapshot contributes once, even if also displayed.
            let proved = current.and_then(|current| match prior_attempt_usage {
                Ok(Some(prior)) => checked_add_attempt_usage(&prior, current)
                    .as_ref()
                    .map(amount),
                Ok(None) => Some(amount(current)),
                Err(()) => None,
            });
            let observed = proved.is_some();
            // A completed call can keep its unproved display amount for
            // diagnostics. Strict pricing never uses an unknown row.
            let usage = proved.or_else(|| {
                if interrupted {
                    None
                } else {
                    display_usage.as_ref().map(amount)
                }
            });
            (usage, observed)
        } else {
            // Keep the old amount. An internal snapshot can prove it but
            // cannot substitute a different amount on this path.
            let proved = match &prior_attempt_usage {
                Ok(None) => true,
                // Routed only: abandoned attempts are summed below (Story 23.6 M12).
                Ok(Some(_)) => plan.is_some(),
                Err(()) => false,
            } && match &attempt_proof {
                AttemptProof::Unproved => false,
                AttemptProof::Display => true,
                AttemptProof::Snapshot(proof) => display_usage
                    .as_ref()
                    .is_some_and(|display| same_usage_amount(display, proof)),
            };
            // A routed call's proved abandoned attempts are part of its spend:
            // summed, never dropped or priced twice. Any other call keeps its
            // display amount, and is Unknown once an earlier attempt was abandoned.
            match (&prior_attempt_usage, display_usage.as_ref()) {
                (Ok(Some(prior)), Some(current)) if plan.is_some() => {
                    let sum = checked_add_attempt_usage(prior, current);
                    (sum.as_ref().map(amount), proved && sum.is_some())
                }
                _ => (display_usage.as_ref().map(amount), proved),
            }
        };
        // A connection that was never established proves nothing was sent: zero,
        // Observed (Story 23.6 g). A timeout, 5xx or any other failure stays unknown.
        let observed = observed
            || matches!(
                &call,
                Ok(Err(crate::domain::errors::ProviderError::ConnectFailed(_)))
            );
        let mut daily = unsettled.daily.take();
        // A request the room refused was never sent: under the cap it gives its hold back and
        // writes no row, as a request the cap refused does.
        let unsent = cap_refused
            || (daily.is_some()
                && matches!(
                    &call,
                    Ok(Err(crate::domain::errors::ProviderError::RoomRefused(_)))
                ));
        if unsent && let Some(grant) = daily.take() {
            grant.release();
        }
        let mut ledger_entry = unsettled.take();
        let mut accounting = Ok(());
        if !unsent
            && (!interrupted
                || !limited
                || plan.is_some()
                || usage.is_some()
                || ask_execution
                    .as_ref()
                    .is_some_and(AskExecution::money_configured))
        {
            ledger_entry.timestamp_ms = chrono::Utc::now().timestamp_millis();
            ledger_entry.usage = usage.unwrap_or(TokenUsage {
                tokens_in: 0,
                tokens_out: 0,
                parent_ctx: parent_ctx_tokens,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            });
            // Under the daily cap a snapshot is proof only when the response ended: cut off,
            // cancelled or failed after one, the rest of it is unknown and stays charged.
            // (A response whose tail ran past the grace is already unproved: `drain_expired`
            // cleared its proof above.)
            let observed = observed && (daily.is_none() || !interrupted);
            ledger_entry.provenance = Some(if observed {
                UsageProvenance::Observed
            } else {
                UsageProvenance::Unknown
            });
            if let Some(grant) = &daily {
                under_cap(&mut ledger_entry, grant, observed);
            }
            if let Some(execution) = &mut ask_execution {
                accounting = execution.price_settled_call(&ledger_entry);
            }
            // Don't race the append against cancellation: once started, its
            // outcome must be known, and nothing else may be admitted first.
            let claimed = work.as_ref().map(|work| {
                work.claim_row(&ledger_entry);
                ledger_entry.clone()
            });
            let mut appended = true;
            let written = match daily {
                Some(grant) => grant.settle(append_owned(&ledger, ledger_entry)).await,
                None => append_owned(&ledger, ledger_entry).await,
            };
            if let Err(e) = written {
                if open_failed {
                    tracing::warn!("Usage ledger append failed on error path: {e}");
                } else {
                    tracing::warn!("Usage ledger append failed: {e}");
                }
                accounting = Err("could not append the provider call's usage receipt");
                appended = false;
            }
            if let (Some(work), Some(entry)) = (&work, &claimed) {
                work.call_settled(entry, appended);
            }
        }
        // A tool-producing response whose usage could not be proved (its tail was
        // cut off) is not continued under a possible limit: no tool is dispatched
        // and no further paid call is admitted.
        if drain_expired
            && stop_reason == StopReason::ToolUse
            && accounting.is_ok()
            && ask_execution
                .as_ref()
                .is_none_or(AskExecution::money_configured)
        {
            accounting = Err("the usage of this call could not be proved");
        }
        let mut stop_after_settlement = false;
        if let Some(execution) = &mut ask_execution {
            let continuation = stream_closed
                && received_turn_complete
                && stop_reason == StopReason::ToolUse
                && !tool_calls.is_empty()
                && !forwarded_error
                && !turn_cancel.is_cancelled();
            stop_after_settlement = execution
                .stopped_after_settlement(ledger.as_ref(), accounting, continuation)
                .await
                || turn_cancel.is_cancelled()
                || forwarded_error;
        }
        // Accounting has settled: append the span before any early return.
        span.record();
        let tool_parent_trace = match (plan.is_some(), span.trace, span.span_id) {
            (true, Some(trace), Some(span_id)) => {
                crate::domain::models::TraceContext::new(hex(&trace), hex(&span_id), 1)
                    .ok()
                    .or_else(|| parent_trace.clone())
            }
            _ => parent_trace.clone(),
        };
        // Hook-gated turn (2br): a held end whose usage could not be settled, or a repaired response that
        // did not end cleanly, can never be a success: the stop check could not run / did not re-check.
        if stop_hooks.is_some()
            && let Some(held) = held_terminal.as_ref().filter(|held| gated(held))
            && (accounting.is_err()
                || (repaired
                    && !matches!(
                        held,
                        StreamChunk::TurnComplete {
                            stop_reason: StopReason::EndTurn,
                            explicit_terminal: true,
                        }
                    )))
        {
            let why = if accounting.is_err() {
                "the usage of this response could not be settled, so the check could not run"
            } else {
                "the repaired response did not end cleanly, so it was not checked again"
            };
            #[rustfmt::skip]
            let _ = event_tx.send(AppEvent::SystemNotice { conversation_id: Some(conversation_id.clone()), level: NoticeLevel::Error, message: format!("The end-of-turn check did not run ({why}); the turn is not reported as completed.") }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b 2br AC3 — the turn producer's own channel carries its single stop-check notice
            return;
        }
        // A stream error is final: it voids every terminal and tool call that preceded it.
        // Nothing is dispatched and nothing continues; the held success is discarded and
        // the turn closes as an inferred cancellation (the error was already published).
        if forwarded_error {
            held_terminal = None;
        }
        if let Some(terminal) = held_terminal.take()
            && accounting.is_ok()
        {
            // Story 23.2a: a settled, genuine end of turn is released only by a settled pass
            // of the operator's stop check. The check runs after the response's usage has
            // settled and never on a handoff, a disconnect, a limit stop or a cancellation.
            let gate = stop_hooks.as_ref().filter(|_| {
                matches!(
                    &terminal,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::EndTurn,
                        explicit_terminal: true,
                    }
                ) && stream_closed
                    && received_turn_complete
                    && !forwarded_error
                    && !stop_after_settlement
                    && !turn_cancel.is_cancelled()
            });
            if let Some(runner) = gate {
                let restricted = agent_restriction.is_some()
                    || activation_set
                        .as_ref()
                        .and_then(|s| {
                            crate::domain::models::SkillToolRestriction::from_active_skills(
                                s.active_skills(),
                            )
                        })
                        .is_some();
                let live_security = Arc::clone(&security);
                let route = Some(turn_origin.route());
                let tainted = context_tainted;
                let admission: Arc<
                    dyn Fn() -> crate::domain::models::hooks::HookAdmission + Send + Sync,
                > = Arc::new(move || {
                    crate::domain::models::hooks::HookAdmission::evaluate(
                        live_security.current_mode(),
                        route,
                        tainted,
                        restricted,
                    )
                });
                // Once a repair started, only a settled pass releases the end: a check that is
                // no longer admitted (peer taint from a repair-time fetch, Plan mode) is a
                // non-success and is not run.
                if repaired
                    && !matches!(
                        admission(),
                        crate::domain::models::hooks::HookAdmission::Eligible
                    )
                {
                    let _ = event_tx.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b AC4 — the turn producer's own channel carries its single stop-check notice
                        conversation_id: Some(conversation_id.clone()),
                        level: NoticeLevel::Error,
                        message: "The end-of-turn check could not be run again after the repair (the turn's authority changed); the turn is not reported as completed.".to_owned(),
                    });
                    return;
                }
                let outcome = runner
                    .run(crate::domain::models::hooks::HookRequest {
                        phase: crate::domain::models::hooks::HookPhase::OnStop,
                        cancel: turn_cancel.clone(),
                        deadline,
                        admission: Arc::clone(&admission),
                        call_id: None,
                    })
                    .await;
                use crate::domain::models::hooks::HookOutcome;
                match outcome {
                    HookOutcome::Passed => {}
                    HookOutcome::NotConfigured | HookOutcome::NotApplicable(_) if !repaired => {}
                    // A settled, trusted failed assertion: one repair request per original turn.
                    HookOutcome::QualityFailed(evidence) if !repaired => {
                        repaired = true;
                        let feedback = crate::domain::models::hooks::render_feedback(&evidence);
                        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                        // Kept on one line each so the ratchet's tag stays beside the send.
                        #[rustfmt::skip]
                        let asked = event_tx.send(AppEvent::HookRepair { conversation_id: conversation_id.clone(), feedback: feedback.clone(), ack: ack_tx }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b AC5 — the turn producer's own channel carries the one internal fold request to its history owner
                        // The next provider request waits for the durable fold; an interrupt,
                        // a deadline, a failed save or a vanished history owner ends the turn
                        // without one.
                        let folded = if asked.is_ok() {
                            interruptible(deadline, Some(&turn_cancel), ack_rx).await
                        } else {
                            Err(Interruption::Cancelled)
                        };
                        let proceed = match folded {
                            Ok(Ok(Ok(()))) => {
                                // The grant must still be effective immediately before the
                                // provider call: entering Plan while the fold was saved
                                // precludes the request even though the save succeeded.
                                matches!(
                                    admission(),
                                    crate::domain::models::hooks::HookAdmission::Eligible
                                ) && !turn_cancel.is_cancelled()
                                    && !deadline_elapsed(deadline)
                            }
                            _ => false,
                        };
                        if !proceed {
                            if !turn_cancel.is_cancelled() && !deadline_elapsed(deadline) {
                                let _ = event_tx.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b AC4 — the turn producer's own channel carries its single stop-check notice
                                    conversation_id: Some(conversation_id.clone()),
                                    level: NoticeLevel::Error,
                                    message: "The end-of-turn check failed and the repair could not proceed (the history could not be saved or the turn's authority changed); the turn is not reported as completed.".to_owned(),
                                });
                            }
                            if let Some(execution) = &mut ask_execution {
                                execution.stopped_before_work();
                            }
                            return;
                        }
                        // The fold is durable: the same history the owner saved goes to the
                        // provider, in the same order.
                        // An empty response is no assistant message: neither the provider nor
                        // a reload (which drops it by the builder's rule) sees one.
                        let text = std::mem::take(&mut accumulated_text);
                        let thinking = std::mem::take(&mut accumulated_thinking);
                        let replay = std::mem::take(&mut accumulated_replay);
                        if !(text.is_empty() && thinking.is_empty()) {
                            messages.push(Message {
                                role: MessageRole::Assistant,
                                content: text,
                                images: vec![],
                                tool_results: vec![],
                                tool_uses: vec![],
                                context_prefix: None,
                                reasoning_content: (!thinking.is_empty()).then_some(thinking),
                                provider_replay: replay,
                            });
                        }
                        messages.push(Message {
                            role: MessageRole::User,
                            content: feedback,
                            images: vec![],
                            tool_results: vec![],
                            tool_uses: vec![],
                            context_prefix: None,
                            reasoning_content: None,
                            provider_replay: vec![],
                        });
                        continue;
                    }
                    other => {
                        // Not a success and not repaired: the held end is discarded.
                        let _ = event_tx.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2a AC5 — the turn producer's own channel carries its single stop-check notice
                            conversation_id: Some(conversation_id.clone()),
                            level: NoticeLevel::Error,
                            message: format!(
                                "The end-of-turn check did not pass ({}); the turn is not reported as completed.",
                                other.reason()
                            ),
                        });
                        return;
                    }
                }
            }
            if let (Some(work), StreamChunk::TurnComplete { stop_reason, .. }) = (&work, &terminal)
            {
                work.note_terminal(stop_reason.clone());
            }
            let released = AppEvent::ProviderChunk {
                conversation_id: conversation_id.clone(),
                chunk: terminal,
            };
            publish_terminal(&work, &event_tx, released);
        }
        if stop_after_settlement {
            return;
        }

        match call {
            Ok(Ok(true)) => {
                // Safety: synthesize TurnComplete if stream ended without one. A
                // provider error already forwarded says what happened; the
                // generic disconnect text would only repeat it.
                // (An error anywhere in the stream makes the response a failure even after
                // a terminal: nothing below this point dispatches a tool or continues.)
                if !received_turn_complete || forwarded_error {
                    tracing::warn!("Provider stream failed or ended without TurnComplete");
                    if !forwarded_error {
                        let event = if matches!(&turn_origin, TurnOrigin::Cron) {
                            AppEvent::CronStreamDisconnected
                        } else {
                            AppEvent::ProviderChunk {
                                conversation_id: conversation_id.clone(),
                                chunk: StreamChunk::Error {
                                    content: "Stream disconnected unexpectedly".to_string(),
                                },
                            }
                        };
                        let _ = event_tx.send(event);
                    }
                    publish_terminal(
                        &work,
                        &event_tx,
                        AppEvent::ProviderChunk {
                            conversation_id: conversation_id.clone(),
                            chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
                        },
                    );
                    return;
                }

                if plan.is_some() && accounting.is_err() && stop_reason != StopReason::ToolUse {
                    // A routed answer is not reported as a success when its receipt failed.
                    let _ = event_tx.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.6 AC7 — the turn producer's own channel carries its single body-free stop notice
                        conversation_id: Some(conversation_id.clone()),
                        level: NoticeLevel::Error,
                        message: "Provider failover stopped: the usage receipt of this answer could not be settled.".to_owned(),
                    });
                    return;
                }
                if stop_reason == StopReason::ToolUse && plan.is_some() && accounting.is_err() {
                    // A routed turn never dispatches tools on an unsettled operation.
                    let _ = event_tx.send(AppEvent::SystemNotice { // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.6 AC7 — the turn producer's own channel carries its single body-free stop notice
                        conversation_id: Some(conversation_id.clone()),
                        level: NoticeLevel::Error,
                        message: "Provider failover stopped: this attempt's usage receipt could not be settled, so its tool calls were not run.".to_owned(),
                    });
                    return;
                }
                if stop_reason == StopReason::ToolUse {
                    // Held while the scheduler owns an executing Bash call.
                    let bash_active = std::sync::atomic::AtomicUsize::new(0);
                    let tool_bound = limited.then_some(ToolExecutionBound {
                        deadline,
                        bash_active: &bash_active,
                    });
                    let scoped_cancel = limited.then(|| turn_cancel.child_token());
                    let tool_cancel = scoped_cancel.as_ref().unwrap_or(&turn_cancel);
                    let tool_interrupted =
                        || limited && (deadline_elapsed(deadline) || tool_cancel.is_cancelled());
                    let scheduled_tools = std::sync::atomic::AtomicBool::new(false);
                    let tool_work = async {
                        // Execute tool calls and continue the loop
                        if tool_calls.is_empty() {
                            // A tool-use stop without a tool call lost the call: the
                            // reply is incomplete, never a synthesized end of turn.
                            tracing::warn!("TurnComplete(ToolUse) but no tool calls collected");
                            for chunk in [
                                StreamChunk::Error {
                                    content: TOOL_USE_WITHOUT_CALL_ERROR.to_owned(),
                                },
                                StreamChunk::inferred_terminal(StopReason::Cancelled),
                            ] {
                                publish_terminal(
                                    &work,
                                    &event_tx,
                                    AppEvent::ProviderChunk {
                                        conversation_id: conversation_id.clone(),
                                        chunk,
                                    },
                                );
                            }
                            return false;
                        }

                        // Build the assistant message with accumulated text and tool_use blocks.
                        // The Anthropic API requires the assistant's tool_use blocks to be
                        // present in the message history for multi-turn tool conversations.
                        let tool_use_msgs: Vec<ToolUseMessage> = tool_calls
                            .iter()
                            .map(|tc| ToolUseMessage {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                input: tc.input.clone(),
                            })
                            .collect();
                        messages.push(Message {
                            role: MessageRole::Assistant,
                            content: std::mem::take(&mut accumulated_text),
                            images: vec![],
                            tool_results: vec![],
                            tool_uses: tool_use_msgs,
                            context_prefix: None,
                            reasoning_content: if accumulated_thinking.is_empty() {
                                None
                            } else {
                                Some(std::mem::take(&mut accumulated_thinking))
                            },
                            provider_replay: std::mem::take(&mut accumulated_replay),
                        });

                        // Create a checkpoint BEFORE executing any tools in this turn (AC2, Story 4-3b).
                        // The checkpoint captures the conversation state just before the assistant's
                        // tool-executing turn. If creation fails, we fall through with a sentinel
                        // CheckpointId(0) — tools run but rewind to this point will be impossible.
                        let checkpoint = match storage
                            .create_checkpoint_for(&conversation_snapshot)
                            .await
                        {
                            Ok(cp) => cp,
                            Err(e) if checkpoint_refused(&e) => {
                                // The history this turn started from is no longer the accepted
                                // one: no checkpoint, snapshot or tool effect may rest on it.
                                tracing::error!("Checkpoint refused before tool execution: {}", e);
                                for chunk in [
                                    StreamChunk::Error {
                                        content: "This conversation changed elsewhere while the turn was starting, so its tools were not run. Try again.".to_string(),
                                    },
                                    StreamChunk::inferred_terminal(StopReason::Cancelled),
                                ] {
                                    let event = AppEvent::ProviderChunk {
                                        conversation_id: conversation_id.clone(),
                                        chunk,
                                    };
                                    publish_terminal(&work, &event_tx, event);
                                }
                                return false;
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to create checkpoint before tool execution: {}",
                                    e
                                );
                                CheckpointId(0)
                            }
                        };
                        // Caller depth = max depth of skills active in this conversation
                        // (0 if none). When the model invokes `activate_skill`, this is
                        // passed to `activate_by_name` so MAX_SKILL_ACTIVATION_DEPTH caps
                        // chains (Story 5-2 AC9).
                        let caller_depth = activation_set
                            .as_ref()
                            .map(|s| {
                                s.active_skills()
                                    .iter()
                                    .map(|a| a.activation_depth)
                                    .max()
                                    .unwrap_or(0)
                            })
                            .unwrap_or(0);
                        tools
                            .set_execution_context(
                                conversation_id.clone(),
                                checkpoint,
                                caller_depth,
                            )
                            .await;
                        // Story Q-6 AC3: the parent context travels with each call (the
                        // scheduler stamps it on the call's `ToolInvocation`), never
                        // through a slot the adapter shares between turns.
                        let task_context = crate::domain::models::TaskCallContext {
                            parent_ctx_tokens,
                            parent_trace: tool_parent_trace.clone(),
                            parent_effort: REQUESTED_EFFORT
                                .try_with(|effort| *effort)
                                .unwrap_or_default(),
                            work: crate::domain::ports::work_events(),
                            background: None,
                            operators_own_wake: false,
                            taint_apart_from_route: false,
                            bar_standing_grants: history_bars_grants,
                            plan_file: PLAN_FILE.try_with(Clone::clone).ok(),
                        };

                        let indexed: Vec<(usize, ToolCallInfo)> =
                            tool_calls.drain(..).enumerate().collect();
                        let (asks, regular): (Vec<_>, Vec<_>) = indexed
                            .into_iter()
                            .partition(|(_, tc)| tc.name == "AskUserQuestion");
                        let mut indexed_results: Vec<(usize, ToolResultMessage)> = Vec::new();

                        for (orig_idx, tc) in asks {
                            if tool_interrupted() {
                                return false;
                            }
                            let question = tc
                                .input
                                .get("question")
                                .and_then(|v| v.as_str())
                                .unwrap_or("(no question text)")
                                .to_string();
                            let choices =
                                crate::domain::events::QuestionChoice::parse_all(&tc.input);
                            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
                            let _ = event_tx.send(AppEvent::AskUserQuestion {
                                conversation_id: conversation_id.clone(),
                                tool_use_id: tc.id.clone(),
                                question,
                                choices,
                                response_tx: resp_tx,
                            });
                            let answer = tokio::select! {
                                a = resp_rx => match a {
                                    Ok(a) => a,
                                    Err(_) => {
                                        if tool_interrupted() {
                                            return false;
                                        }
                                        publish_terminal(&work, &event_tx, AppEvent::ProviderChunk {
                                            conversation_id: conversation_id.clone(),
                                            chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
                                        });
                                        return false;
                                    }
                                },
                                _ = tool_cancel.cancelled() => {
                                    if tool_interrupted() {
                                        return false;
                                    }
                                    let _ = event_tx.send(AppEvent::ProviderChunk {
                                        conversation_id: conversation_id.clone(),
                                        chunk: StreamChunk::ToolResult {
                                            id: tc.id.clone(),
                                            content: "Tool execution cancelled".to_string(),
                                            is_error: true,
                                            operator_private: false,
                                            writer_only: false,
                                            diff: crate::domain::models::WriteDiffState::NotAWrite,
                                            images: vec![],
                                        },
                                    });
                                    publish_terminal(&work, &event_tx, AppEvent::ProviderChunk {
                                        conversation_id: conversation_id.clone(),
                                        chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
                                    });
                                    return false;
                                }
                            };
                            let result = crate::domain::models::ToolResult {
                                tool_use_id: tc.id.clone(),
                                content: answer.clone(),
                                is_error: false,
                                images: vec![],
                            };
                            let _ = event_tx.send(AppEvent::ProviderChunk {
                                conversation_id: conversation_id.clone(),
                                chunk: StreamChunk::ToolResult {
                                    id: result.tool_use_id.clone(),
                                    content: result.content.clone(),
                                    is_error: result.is_error,
                                    operator_private: false,
                                    writer_only: false,
                                    // AskUserQuestion answer — not a file write.
                                    diff: crate::domain::models::WriteDiffState::NotAWrite,
                                    images: vec![],
                                },
                            });
                            indexed_results.push((
                                orig_idx,
                                ToolResultMessage {
                                    tool_use_id: result.tool_use_id,
                                    content: result.content,
                                    is_error: result.is_error,
                                    images: result.images,
                                },
                            ));
                        }

                        if !regular.is_empty() {
                            if tool_interrupted() {
                                return false;
                            }
                            let batch_with_idx: Vec<(
                                usize,
                                crate::domain::models::ToolCallRequest,
                            )> = regular
                                .iter()
                                .map(|(orig_idx, tc)| {
                                    (
                                        *orig_idx,
                                        crate::domain::models::ToolCallRequest {
                                            id: tc.id.clone(),
                                            tool_name: tc.name.clone(),
                                            input: tc.input.clone(),
                                        },
                                    )
                                })
                                .collect();
                            let source = turn_origin.approval_source(&conversation_id);
                            let own_wake_now = !foreign_taint
                                && own_wake_lineage
                                    .as_ref()
                                    .is_some_and(|lineage| !lineage.is_restricted());
                            let requests: Vec<crate::domain::models::ToolCallRequest> =
                                batch_with_idx.iter().map(|(_, req)| req.clone()).collect();
                            let provenance = if context_tainted {
                                ProvenanceTag::SelfOriginated
                            } else {
                                ProvenanceTag::UserOriginated
                            };
                            // Activation changes policy immediately. A provider may emit
                            // `activate_skill` beside another call in one response, so run
                            // that batch in wire order and refresh the enforcement snapshot
                            // after each successful activation. Ordinary batches retain the
                            // scheduler's parallel-safe fast path.
                            let terminal = if requests
                                .iter()
                                .any(|request| request.tool_name == "activate_skill")
                            {
                                let mut terminal = Vec::with_capacity(requests.len());
                                for request in requests {
                                    if tool_interrupted() {
                                        return false;
                                    }
                                    scheduled_tools
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                    let mut one = {
                                        let skill_restriction =
                                            activation_set.as_ref().and_then(|s| {
                                                crate::domain::models::SkillToolRestriction::from_active_skills(
                                                    s.active_skills(),
                                                )
                                            });
                                        tool_scheduler
                                            .clone()
                                            .schedule_with_provenance_and_restriction_until(
                                                source.clone(),
                                                vec![request],
                                                tool_cancel.clone(),
                                                skill_restriction.as_ref(),
                                                agent_restriction.as_ref(),
                                                provenance,
                                                Some(turn_origin.route()),
                                                tool_bound,
                                                crate::domain::models::TaskCallContext {
                                                    background: Some(background_for(
                                                        owned_turn.as_ref(),
                                                        parent_route.as_ref(),
                                                        context_tainted,
                                                        foreign_taint,
                                                        host_refusal,
                                                        agent_restriction.as_ref(),
                                                        skill_restriction.as_ref(),
                                                    )),
                                                    operators_own_wake: own_wake_now,
                                                    taint_apart_from_route: apart_from_route,
                                                    ..task_context.clone()
                                                },
                                                hooks.as_ref(),
                                            )
                                            .await
                                    };
                                    if tool_interrupted() {
                                        return false;
                                    }
                                    let activated = one.iter().any(|call| {
                                        matches!(
                                            call,
                                            ToolCall::Success {
                                                request,
                                                result,
                                                ..
                                            } if request.tool_name == "activate_skill"
                                                && !result.is_error
                                        )
                                    });
                                    terminal.append(&mut one);
                                    if activated {
                                        if let Some(activator) = &skill_activator {
                                            activation_set =
                                                activator.snapshot_for_turn(&conversation_id).await;
                                        }
                                    }
                                }
                                terminal
                            } else {
                                let skill_restriction = activation_set.as_ref().and_then(|s| {
                                    crate::domain::models::SkillToolRestriction::from_active_skills(
                                        s.active_skills(),
                                    )
                                });
                                scheduled_tools.store(true, std::sync::atomic::Ordering::Relaxed);
                                tool_scheduler
                                    .clone()
                                    .schedule_with_provenance_and_restriction_until(
                                        source,
                                        requests,
                                        tool_cancel.clone(),
                                        skill_restriction.as_ref(),
                                        agent_restriction.as_ref(),
                                        provenance,
                                        Some(turn_origin.route()),
                                        tool_bound,
                                        crate::domain::models::TaskCallContext {
                                            background: Some(background_for(
                                                owned_turn.as_ref(),
                                                parent_route.as_ref(),
                                                context_tainted,
                                                foreign_taint,
                                                host_refusal,
                                                agent_restriction.as_ref(),
                                                skill_restriction.as_ref(),
                                            )),
                                            operators_own_wake: own_wake_now,
                                            taint_apart_from_route: apart_from_route,
                                            ..task_context.clone()
                                        },
                                        hooks.as_ref(),
                                    )
                                    .await
                            };
                            if tool_interrupted() {
                                return false;
                            }
                            for note in hooks.iter().flat_map(|hooks| hooks.take_notes()) {
                                #[rustfmt::skip]
                                let _ = event_tx.send(AppEvent::SystemNotice { conversation_id: Some(conversation_id.clone()), level: NoticeLevel::Advisory, message: note }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b AC1 — the turn producer's own channel carries the operator-facing report of a failed after-tool check beside the tool result
                            }
                            if terminal.iter().any(|call| {
                                matches!(
                                    call,
                                    ToolCall::Success { request, result, .. }
                                        if crate::domain::models::tool_output::result_taints_context(
                                            &request.tool_name,
                                            &request.input,
                                            result.is_error,
                                        )
                                )
                            }) {
                                context_tainted = true;
                                foreign_taint = true;
                                apart_from_route = true;
                            }
                            // Reading back a stored result carries the producer's taint into
                            // this turn, whichever turn (or process) produced it.
                            for call in &terminal {
                                if let ToolCall::Success {
                                    request, result, ..
                                } = call
                                    && request.tool_name
                                        == crate::domain::models::tool_output::READ_TOOL_NAME
                                    && !result.is_error
                                    && let Some(reference) =
                                        request.input.get("reference").and_then(|v| v.as_str())
                                    && storage.tool_output_taint(&conversation_id, reference).await
                                        != Some(false)
                                {
                                    context_tainted = true;
                                    foreign_taint = true;
                                    apart_from_route = true;
                                }
                            }
                            // Paths a Write in THIS batch has already
                            // snapshotted. Snapshots are first-write-wins per
                            // (checkpoint, path), so a later write to the same
                            // path must not read the earlier write's original
                            // and present both changes as its own.
                            let mut written_paths: std::collections::HashSet<std::path::PathBuf> =
                                std::collections::HashSet::new();
                            let workspace_root = tools.workspace_root();
                            for (i, call) in terminal.into_iter().enumerate() {
                                let (id, content, is_error, was_cancelled, images) = match call {
                                    ToolCall::Success { id, result, .. } => {
                                        (id, result.output, result.is_error, false, result.images)
                                    }
                                    ToolCall::Error { id, error, .. } => {
                                        (id, error, true, false, Vec::new())
                                    }
                                    ToolCall::Cancelled { id, reason, .. } => (
                                        id,
                                        format!("Tool execution cancelled: {}", reason),
                                        true,
                                        true,
                                        Vec::new(),
                                    ),
                                    _ => (
                                        batch_with_idx[i].1.id.clone(),
                                        "Internal scheduler error: unexpected non-terminal state"
                                            .to_string(),
                                        true,
                                        false,
                                        Vec::new(),
                                    ),
                                };
                                // Story 19.1 A3: display diff for completed,
                                // non-error Writes (snapshot read-back).
                                // Provider-facing bytes are untouched (A5).
                                let diff = if is_error {
                                    WriteDiffState::NotAWrite
                                } else {
                                    write_display_diff(
                                        storage.as_ref(),
                                        &conversation_id,
                                        checkpoint,
                                        &batch_with_idx[i].1,
                                        workspace_root.as_deref(),
                                        &written_paths,
                                    )
                                    .await
                                };
                                if matches!(
                                    batch_with_idx[i].1.tool_name.as_str(),
                                    "Write" | "write"
                                ) {
                                    if let Some(p) = batch_with_idx[i]
                                        .1
                                        .input
                                        .get("file_path")
                                        .and_then(|v| v.as_str())
                                        .and_then(|p| {
                                            resolve_write_path(workspace_root.as_deref(), p)
                                        })
                                    {
                                        written_paths.insert(p);
                                    }
                                }
                                let _ = event_tx.send(AppEvent::ProviderChunk {
                                    conversation_id: conversation_id.clone(),
                                    chunk: StreamChunk::ToolResult {
                                        id: id.clone(),
                                        content: content.clone(),
                                        is_error,
                                        operator_private: batch_with_idx[i].1.tool_name
                                            == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME,
                                        writer_only: tools.results_are_operator_private(
                                            &batch_with_idx[i].1.tool_name,
                                        ),
                                        diff,
                                        images: images.clone(),
                                    },
                                });
                                // Keep the authenticated handoff on the local event, never
                                // in the tool result sent back to the provider.
                                #[cfg(feature = "session-visit")]
                                let content = {
                                    let mut content = content;
                                    strip_provider_task_frame(
                                        &batch_with_idx[i].1.tool_name,
                                        &mut content,
                                    );
                                    content
                                };
                                indexed_results.push((
                                    batch_with_idx[i].0,
                                    ToolResultMessage {
                                        tool_use_id: id,
                                        content,
                                        is_error,
                                        images,
                                    },
                                ));
                                if was_cancelled {
                                    if tool_interrupted() {
                                        return false;
                                    }
                                    publish_terminal(
                                        &work,
                                        &event_tx,
                                        AppEvent::ProviderChunk {
                                            conversation_id: conversation_id.clone(),
                                            chunk: StreamChunk::inferred_terminal(
                                                StopReason::Cancelled,
                                            ),
                                        },
                                    );
                                    return false;
                                }
                            }
                        }

                        indexed_results.sort_by_key(|(idx, _)| *idx);
                        let tool_result_messages: Vec<ToolResultMessage> =
                            indexed_results.into_iter().map(|(_, msg)| msg).collect();

                        // Append tool results as a user message for the next completion
                        messages.push(Message {
                            role: MessageRole::User,
                            content: String::new(),
                            images: vec![],
                            tool_results: tool_result_messages,
                            tool_uses: vec![],
                            context_prefix: None,
                            reasoning_content: None,
                            provider_replay: vec![],
                        });

                        true
                    };
                    let mut child_cleanup = None;
                    let result = {
                        tokio::pin!(tool_work);
                        if limited {
                            let result =
                                interruptible(deadline, Some(&turn_cancel), &mut tool_work).await;
                            if result.is_err()
                                && bash_active.load(std::sync::atomic::Ordering::Relaxed) != 0
                            {
                                tool_cancel.cancel();
                                if let Ok(barrier) = crate::adapters::stop_signal::CHILD_CLEANUP
                                    .try_with(Clone::clone)
                                {
                                    // Drop the batch before waiting: only the
                                    // independently owned child is mandatory.
                                    child_cleanup = Some(barrier);
                                } else {
                                    // Non-headless callers have no scoped owner.
                                    let _ = tool_work.as_mut().await;
                                }
                            }
                            result
                        } else {
                            Ok(tool_work.as_mut().await)
                        }
                    };
                    if let Some(children) = child_cleanup {
                        children.close_and_wait().await;
                    }
                    if let Some(execution) = &mut ask_execution {
                        if result.is_err() || tool_interrupted() {
                            tool_cancel.cancel();
                            if scheduled_tools.load(std::sync::atomic::Ordering::Relaxed) {
                                tool_scheduler
                                    .cancel_ask_approvals(
                                        &turn_origin.approval_source(&conversation_id),
                                    )
                                    .await;
                            }
                            execution.stopped_before_work();
                            return;
                        }
                    }
                    if !result.unwrap_or(false) {
                        return;
                    }
                } else {
                    return;
                }
            }
            Ok(Err(e)) => {
                // A request the room refused is not a provider failure: no replacement is
                // tried (it would be refused for the same reason) and the turn ends with the
                // sentence that says nothing was sent.
                if !matches!(e, crate::domain::errors::ProviderError::RoomRefused(_))
                    && let Some(plan) = &plan
                {
                    // The attempt is settled (ledger row, span, limits). Only now may
                    // the next permitted candidate be considered; the loop top
                    // rechecks cancellation and every limit before it is admitted.
                    // A replacement is admitted only after this attempt's receipt
                    // settled; a failed append stops the turn on every surface.
                    // The replacement's own assembly (history trimmed to its window, its
                    // skill catalog cap) replaces the request-local material; it is the
                    // same canonical turn, and nothing was delivered yet (`latched`).
                    let rebuilt: Option<(Vec<Message>, String, u32)> =
                        if steering.is_some() && accounting.is_ok() {
                            DESTINATIONS
                                .try_with(|all| {
                                    all.get(cursor).and_then(Option::as_ref).map(|request| {
                                        (
                                            request.messages.clone(),
                                            request.system_prompt.clone(),
                                            request.max_tokens,
                                        )
                                    })
                                })
                                .ok()
                                .flatten()
                        } else {
                            None
                        };
                    let next = if accounting.is_err() {
                        Next::Stop(crate::domain::models::failover::StopCause::Refused(
                            "this attempt's usage receipt could not be settled",
                        ))
                    } else if let Some((alternate, prompt, max_tokens)) = &rebuilt {
                        let mut probe = options.clone();
                        probe.system_prompt.clone_from(prompt);
                        probe.max_tokens = *max_tokens;
                        plan.next(cursor, &e, latched || block_carried, alternate, &probe)
                    } else {
                        plan.next(cursor, &e, latched || block_carried, &messages, &options)
                    };
                    let next = match next {
                        Next::Stop(crate::domain::models::failover::StopCause::NoReplay(
                            reason,
                        )) if !latched => {
                            Next::Stop(crate::domain::models::failover::StopCause::Carried(reason))
                        }
                        other => other,
                    };
                    match next {
                        Next::Switch(reason) => {
                            let from = &plan.targets()[cursor].target;
                            let to = &plan.targets()[cursor + 1].target;
                            // Emitted once the replacement is actually admitted.
                            pending_switch_notice = Some(render_switch(None, from, to, reason));
                            cursor += 1;
                            options.model = plan.targets()[cursor].target.model.clone();
                            // The effort was resolved for the primary model; a replacement
                            // model gets its own provider default, never another's tier.
                            options.reasoning = crate::domain::models::Reasoning::ModelDefault;
                            if let Some((alternate, prompt, max_tokens)) = rebuilt {
                                messages = alternate;
                                options.system_prompt = prompt;
                                options.max_tokens = max_tokens;
                            }
                            // The turn that is persisted names the model that answers.
                            if let Some(mailbox) = steering.as_ref() {
                                mailbox.set_answering_model(&options.model);
                            }
                            switching = true;
                            continue;
                        }
                        Next::Stop(cause) => {
                            let message = render_stop(
                                None,
                                &plan.targets()[cursor].target,
                                cursor + 1,
                                &cause,
                            );
                            send_failover_notice(
                                &event_tx,
                                &conversation_id,
                                NoticeLevel::Error,
                                message,
                            );
                            return;
                        }
                    }
                }
                let _ = event_tx.send(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.clone()),
                    level: NoticeLevel::Error,
                    message: format!("{e}"),
                });
                return;
            }
            Ok(Ok(false)) | Err(_) => return,
        }
    }
}

/// Get current unix timestamp in milliseconds.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(all(test, feature = "session-visit"))]
mod worker_report_boundary_tests {
    use super::strip_provider_task_frame;
    use crate::domain::models::worker_report::{ReportCapture, frame};

    #[test]
    fn provider_receives_only_original_authenticated_task_output() {
        for original in ["", "first\nsecond\n", "échec"] {
            let mut content = frame(ReportCapture::Unavailable, original);
            strip_provider_task_frame("task", &mut content);
            assert_eq!(content, original);
        }
    }

    #[test]
    fn provider_keeps_other_tools_and_unauthenticated_text_literal() {
        let framed = frame(ReportCapture::Unstructured, "original");
        let mut other_tool = framed.clone();
        strip_provider_task_frame("other", &mut other_tool);
        assert_eq!(other_tool, framed);

        let mut forged = format!("{framed}tampered");
        let original = forged.clone();
        strip_provider_task_frame("task", &mut forged);
        assert_eq!(forged, original);
    }
}

/// Monotonic reading for span timing. Identical to `Instant::now()` in the
/// shipped build; unit tests substitute a per-thread controlled clock.
#[cfg(not(test))]
#[inline]
fn span_now() -> std::time::Instant {
    std::time::Instant::now()
}

/// The single body-free failover notice the turn producer emits on its own
/// channel (23.6 AC8): refusal, switch and stop notices all pass through here.
#[rustfmt::skip]
fn send_failover_notice(event_tx: &mpsc::UnboundedSender<AppEvent>, conversation_id: &str, level: NoticeLevel, message: String) {
    let _ = event_tx.send(AppEvent::SystemNotice { conversation_id: Some(conversation_id.to_string()), level, message }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.6 AC8 — the turn producer's own channel carries its single body-free failover notice
}

#[cfg(test)]
fn span_now() -> std::time::Instant {
    controlled_clock::now()
}

/// Test-only clock for span timing. While `install` is held on a thread,
/// `span_now` returns a fixed base moved only by `advance`; with none
/// installed it is the real monotonic clock, so other tests are unaffected.
#[cfg(test)]
mod controlled_clock {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    thread_local! {
        static NOW: Cell<Option<(Instant, Duration)>> = const { Cell::new(None) };
    }

    pub(super) struct Installed;

    pub(super) fn install() -> Installed {
        NOW.set(Some((Instant::now(), Duration::ZERO)));
        Installed
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            NOW.set(None);
        }
    }

    pub(super) fn advance(by: Duration) {
        if let Some((base, offset)) = NOW.get() {
            NOW.set(Some((base, offset + by)));
        }
    }

    pub(super) fn now() -> Instant {
        match NOW.get() {
            Some((base, offset)) => base + offset,
            None => Instant::now(),
        }
    }
}

#[cfg(test)]
mod local_trace_tests {
    use std::future::Future;
    use std::num::NonZeroU64;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use futures::FutureExt;
    use tokio::sync::Mutex;

    use super::*;
    use crate::domain::errors::{ProviderError, StorageError};
    use crate::domain::models::router::ModelTier;
    use crate::domain::models::{ModelDescriptor, ToolDefinition};
    use crate::domain::ports::ProbeOutcome;
    use crate::domain::ports::local_trace::LocalTraceRecorder;
    use crate::infrastructure::runtime::ask_limits::AskLimitReason;

    type Log = Arc<Mutex<Vec<&'static str>>>;

    /// The fixtures are single-task and straight-line, so a lock is never contended.
    fn held<T>(mutex: &Mutex<T>) -> tokio::sync::MutexGuard<'_, T> {
        mutex.try_lock().expect("fixture lock is uncontended")
    }

    /// Controlled-clock steps (see `controlled_clock`): opening the provider
    /// stream, the terminal chunk being yielded, the start of accounting, and
    /// the time the ledger write stays held. All differ so every capture
    /// point gives a distinct duration.
    const STREAM_OPEN: Duration = Duration::from_millis(250);
    const TERMINAL_CHUNK: Duration = Duration::from_secs(1);
    const STREAM_EOF: Duration = Duration::from_secs(2);
    const ACCOUNTING_START: Duration = Duration::from_secs(3);
    const HELD: Duration = Duration::from_secs(5);

    /// Moves the controlled clock when the terminal chunk is actually
    /// yielded to the consumer; other chunks pass through.
    fn tick(chunk: StreamChunk) -> StreamChunk {
        if matches!(chunk, StreamChunk::TurnComplete { .. }) {
            controlled_clock::advance(TERMINAL_CHUNK);
        }
        chunk
    }

    /// Yields nothing; chained after a finite script it advances the clock
    /// only when the consumer polls past the last chunk, i.e. at the poll
    /// that returns end-of-stream.
    fn eof_tick() -> impl futures::Stream<Item = StreamChunk> {
        futures::stream::once(async { controlled_clock::advance(STREAM_EOF) })
            .filter_map(|()| futures::future::ready(None::<StreamChunk>))
    }

    #[derive(Default)]
    struct Recorder {
        log: Log,
        rows: Arc<Mutex<Vec<Row>>>,
        spans: Mutex<Vec<(String, ProviderSpan)>>,
    }

    impl LocalTraceRecorder for Recorder {
        fn record(&self, session_id: &str, span: ProviderSpan) {
            held(&self.log).push("span");
            held(&self.spans).push((session_id.into(), span));
        }
    }

    impl Recorder {
        fn spans(&self) -> Vec<(String, ProviderSpan)> {
            held(&self.spans).clone()
        }
    }

    fn recorder() -> (Arc<Recorder>, TraceRecorder) {
        let recorder = Arc::new(Recorder::default());
        let handle: TraceRecorder = recorder.clone();
        (recorder, handle)
    }

    fn running(guard: &mut SpanGuard<'_>, start_unix_nano: u64) {
        guard.begin(
            Some(([1; 16], [2; 8])),
            Some(start_unix_nano),
            Instant::now(),
        );
    }

    // ── guard ─────────────────────────────────────────────────────────

    #[test]
    fn disabled_guard_does_no_work() {
        let mut guard = SpanGuard::new(None, "s");
        guard.start();
        guard.freeze(OperationOutcome::Ok);
        guard.record();
        assert!(matches!(guard.state, SpanState::Idle));
        assert!(!guard.is_running());
    }

    #[test]
    fn end_is_checked_start_plus_monotonic_elapsed_and_recorded_once() {
        let (recorder, handle) = recorder();
        {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            running(&mut guard, 1_000);
            guard.freeze_after(OperationOutcome::Ok, Duration::from_nanos(250));
            // A later outcome never replaces the frozen one.
            guard.freeze_after(OperationOutcome::ProviderError, Duration::from_nanos(900));
            assert!(recorder.spans().is_empty(), "nothing before record()");
            guard.record();
            guard.record();
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1, "drop after record must not write again");
        let (session, span) = &spans[0];
        assert_eq!(session, "sess");
        assert_eq!(span.start_unix_nano(), 1_000);
        assert_eq!(span.end_unix_nano(), 1_250);
        assert_eq!(span.outcome(), OperationOutcome::Ok);
        assert_eq!(span.trace_id(), "01".repeat(16));
        assert_eq!(span.span_id(), "02".repeat(8));
        assert_eq!(span.validate(), Ok(()));
    }

    #[test]
    fn drop_while_running_records_aborted_once() {
        let (recorder, handle) = recorder();
        {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            running(&mut guard, 5);
            assert!(guard.is_running());
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].1.outcome(), OperationOutcome::Aborted);
        assert_eq!(spans[0].1.start_unix_nano(), 5);
        assert!(spans[0].1.end_unix_nano() >= 5);
    }

    #[test]
    fn drop_while_frozen_preserves_the_measured_outcome() {
        let (recorder, handle) = recorder();
        {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            running(&mut guard, 7);
            guard.freeze_after(OperationOutcome::Deadline, Duration::from_nanos(3));
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].1.outcome(), OperationOutcome::Deadline);
        assert_eq!(spans[0].1.end_unix_nano(), 10);
    }

    #[test]
    fn never_started_guard_writes_nothing() {
        let (recorder, handle) = recorder();
        {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            guard.freeze(OperationOutcome::Cancelled);
            guard.record();
        }
        assert!(recorder.spans().is_empty());
    }

    #[test]
    fn missing_entropy_clock_or_overflow_skips_without_fabricating() {
        let (recorder, handle) = recorder();
        for (ids, start) in [
            (None, Some(1)),
            (Some(([1; 16], [2; 8])), None),
            (Some(([0; 16], [2; 8])), Some(1)),
            (Some(([1; 16], [0; 8])), Some(1)),
        ] {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            guard.begin(ids, start, Instant::now());
            assert!(matches!(guard.state, SpanState::Done));
            guard.freeze(OperationOutcome::Ok);
            guard.record();
        }
        // End would overflow u64: no span, no saturated or zero end.
        {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            running(&mut guard, u64::MAX);
            guard.freeze_after(OperationOutcome::Ok, Duration::from_nanos(1));
            guard.record();
        }
        assert!(recorder.spans().is_empty());
    }

    #[test]
    fn real_start_mints_fresh_nonzero_ids_per_operation() {
        let (recorder, handle) = recorder();
        for _ in 0..2 {
            let mut guard = SpanGuard::new(Some(&handle), "sess");
            guard.start();
            guard.freeze(OperationOutcome::Ok);
            guard.record();
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 2);
        for (_, span) in &spans {
            assert_eq!(span.validate(), Ok(()));
        }
        assert_ne!(spans[0].1.trace_id(), spans[1].1.trace_id());
        assert_ne!(spans[0].1.span_id(), spans[1].1.span_id());
    }

    #[test]
    fn a_replacement_attempt_joins_the_owning_trace_with_its_own_span() {
        let (recorder, handle) = recorder();
        let mut carried = None;
        for _ in 0..2 {
            let mut guard = SpanGuard::new(Some(&handle), "sess").with_trace(carried.take());
            guard.start();
            carried = guard.trace;
            guard.freeze(OperationOutcome::Ok);
            guard.record();
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].1.trace_id(), spans[1].1.trace_id());
        assert_ne!(spans[0].1.span_id(), spans[1].1.span_id());
    }

    // ── classification ────────────────────────────────────────────────

    #[test]
    fn classification_table() {
        type Call = Result<Result<bool, ()>, Interruption>;
        let end = StopReason::EndTurn;
        let cases: [(
            Call,
            Option<Interruption>,
            bool,
            bool,
            StopReason,
            OperationOutcome,
        ); 14] = [
            // open failure and forwarded errors win everything
            (
                Ok(Err(())),
                None,
                false,
                false,
                end.clone(),
                OperationOutcome::ProviderError,
            ),
            (
                Ok(Err(())),
                Some(Interruption::Cancelled),
                false,
                false,
                end.clone(),
                OperationOutcome::ProviderError,
            ),
            (
                Ok(Ok(true)),
                None,
                true,
                true,
                end.clone(),
                OperationOutcome::ProviderError,
            ),
            (
                Err(Interruption::Cancelled),
                None,
                false,
                true,
                end.clone(),
                OperationOutcome::ProviderError,
            ),
            // interruptions
            (
                Err(Interruption::Cancelled),
                Some(Interruption::Cancelled),
                false,
                false,
                end.clone(),
                OperationOutcome::Cancelled,
            ),
            (
                Err(Interruption::Deadline),
                None,
                false,
                false,
                end.clone(),
                OperationOutcome::Deadline,
            ),
            // per-chunk boundary: cancellation wins a simultaneous check
            (
                Ok(Ok(false)),
                Some(Interruption::Cancelled),
                false,
                false,
                end.clone(),
                OperationOutcome::Cancelled,
            ),
            (
                Ok(Ok(false)),
                None,
                false,
                false,
                end.clone(),
                OperationOutcome::Deadline,
            ),
            // EOF
            (
                Ok(Ok(true)),
                None,
                false,
                false,
                end.clone(),
                OperationOutcome::Incomplete,
            ),
            (
                Ok(Ok(true)),
                None,
                true,
                false,
                StopReason::Cancelled,
                OperationOutcome::Cancelled,
            ),
            (
                Ok(Ok(true)),
                None,
                true,
                false,
                end.clone(),
                OperationOutcome::Ok,
            ),
            (
                Ok(Ok(true)),
                None,
                true,
                false,
                StopReason::ToolUse,
                OperationOutcome::Ok,
            ),
            (
                Ok(Ok(true)),
                None,
                true,
                false,
                StopReason::MaxTokens,
                OperationOutcome::Ok,
            ),
            // a cancelled token does not rewrite a normal terminal
            (
                Ok(Ok(true)),
                Some(Interruption::Cancelled),
                true,
                false,
                end,
                OperationOutcome::Ok,
            ),
        ];
        for (index, (call, cancelled, terminal, forwarded, stop, expected)) in
            cases.into_iter().enumerate()
        {
            assert_eq!(
                classify_outcome(&call, cancelled, terminal, forwarded, &stop),
                expected,
                "case {index}"
            );
        }
    }

    // ── run_turn_recorded ─────────────────────────────────────────────

    #[derive(Clone)]
    enum Open {
        Stream(Vec<StreamChunk>),
        Pending(Vec<StreamChunk>),
        /// Chunks, then one more chunk after a delay (a usage frame in the stream's tail).
        Late(Vec<StreamChunk>, Duration, StreamChunk),
        Fail,
    }

    struct Scripted(Open);

    #[async_trait]
    impl StreamingProvider for Scripted {
        async fn stream_completion(
            &self,
            _messages: Vec<Message>,
            _options: CompletionOptions,
        ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
            controlled_clock::advance(STREAM_OPEN);
            match &self.0 {
                Open::Fail => Err(ProviderError::ConnectionFailed("scripted".into())),
                Open::Stream(chunks) => Ok(Box::pin(
                    futures::stream::iter(chunks.clone())
                        .map(tick)
                        .chain(eof_tick()),
                )),
                Open::Pending(chunks) => Ok(Box::pin(
                    futures::stream::iter(chunks.clone())
                        .map(tick)
                        .chain(futures::stream::pending()),
                )),
                Open::Late(chunks, delay, late) => {
                    let (delay, late) = (*delay, late.clone());
                    Ok(Box::pin(
                        futures::stream::iter(chunks.clone()).map(tick).chain(
                            futures::stream::once(async move {
                                tokio::time::sleep(delay).await;
                                late
                            }),
                        ),
                    ))
                }
            }
        }

        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }

        fn provider_id(&self) -> String {
            "scripted".into()
        }

        fn list_models(&self) -> Vec<ModelDescriptor> {
            vec![]
        }

        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: Duration::ZERO,
            })
        }
    }

    /// What the ledger saw of one provider call: tokens in, tokens out and
    /// provenance. Never a prompt, header or credential.
    type Row = (u32, u32, Option<UsageProvenance>);

    #[derive(Clone)]
    enum Gate {
        Open,
        /// The write never completes.
        Forever,
        /// The write completes only when the test releases it.
        Until(Arc<tokio::sync::Notify>),
    }

    struct LoggingLedger {
        log: Log,
        rows: Arc<Mutex<Vec<Row>>>,
        gate: Gate,
    }

    #[async_trait]
    impl UsageLedgerPort for LoggingLedger {
        async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
            controlled_clock::advance(ACCOUNTING_START);
            held(&self.log).push("ledger");
            held(&self.rows).push((
                entry.usage.tokens_in,
                entry.usage.tokens_out,
                entry.provenance,
            ));
            match &self.gate {
                Gate::Open => {}
                Gate::Forever => futures::future::pending::<()>().await,
                Gate::Until(release) => {
                    release.notified().await;
                    held(&self.log).push("released");
                }
            }
            Ok(())
        }

        async fn read_session(
            &self,
            _session_id: &str,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(Vec::new())
        }

        async fn read_since(
            &self,
            _since_unix_ms: i64,
            _mode: crate::domain::ports::LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(Vec::new())
        }
    }

    /// The ports one `run_turn_recorded` future runs over.
    struct Wiring {
        provider: Arc<dyn StreamingProvider>,
        security: Arc<dyn SecurityPort>,
        tools: Arc<dyn ToolSetPort>,
        gate: Gate,
        ask: Option<AskExecution>,
        cancel: CancellationToken,
    }

    /// One `run_turn_recorded` future; the receiver keeps the event channel
    /// open.
    fn turn_with(
        wiring: Wiring,
        recorder: &Arc<Recorder>,
        recording: bool,
    ) -> (impl Future<Output = ()>, mpsc::UnboundedReceiver<AppEvent>) {
        turn_routed(wiring, recorder, recording, TurnRoute::Single)
    }

    fn turn_routed(
        wiring: Wiring,
        recorder: &Arc<Recorder>,
        recording: bool,
        route: TurnRoute,
    ) -> (impl Future<Output = ()>, mpsc::UnboundedReceiver<AppEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let Wiring {
            provider,
            security,
            tools,
            gate,
            ask,
            cancel,
        } = wiring;
        let approval = crate::domain::services::approval_runtime::ApprovalRuntime::new(
            16,
            Arc::new(crate::adapters::noop::NoOpApprovalPersistence),
        );
        let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval, 16);
        let handle: TraceRecorder = recorder.clone();
        let fut = run_turn_recorded(
            provider,
            vec![Message {
                role: MessageRole::User,
                content: "hi".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            }],
            CompletionOptions {
                // Story 22.1a K6: the turn's snapshot, carried by every request.
                reasoning: crate::domain::models::Reasoning::Effort(
                    crate::domain::models::Effort::High,
                ),
                session_id: None,
                model: "test".into(),
                max_tokens: 10,
                system_prompt: String::new(),
                temperature: None,
                tools: Vec::<ToolDefinition>::new(),
            },
            tx,
            security,
            tools,
            scheduler,
            "conv-1".into(),
            Arc::new(crate::adapters::noop::NoOpStorage),
            crate::domain::models::Conversation::default(),
            None,
            None,
            cancel,
            Arc::new(LoggingLedger {
                log: recorder.log.clone(),
                rows: recorder.rows.clone(),
                gate,
            }),
            ResolvedModel {
                model: "test".into(),
                tier: ModelTier::CheapAgentic,
                escalation_reason: EscalationReason::None,
            },
            None,
            0,
            None,
            "sess-1".into(),
            TurnOrigin::Interactive,
            false,
            None,
            ask,
            recording.then_some(handle),
            route,
        );
        (fut, rx)
    }

    /// One `run_turn_recorded` future over no-op ports.
    fn turn(
        open: Open,
        ledger_hold: bool,
        recorder: &Arc<Recorder>,
        recording: bool,
    ) -> (impl Future<Output = ()>, mpsc::UnboundedReceiver<AppEvent>) {
        turn_with(
            Wiring {
                provider: Arc::new(Scripted(open)),
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: if ledger_hold {
                    Gate::Forever
                } else {
                    Gate::Open
                },
                ask: None,
                cancel: CancellationToken::new(),
            },
            recorder,
            recording,
        )
    }

    fn terminal(stop_reason: StopReason) -> StreamChunk {
        StreamChunk::provider_terminal(stop_reason)
    }

    fn text() -> StreamChunk {
        StreamChunk::Text {
            content: "x".into(),
            parent_tool_use_id: None,
        }
    }

    #[tokio::test]
    async fn each_resolution_records_one_classified_span_after_the_ledger() {
        let cases = [
            (
                Open::Stream(vec![text(), terminal(StopReason::EndTurn)]),
                OperationOutcome::Ok,
            ),
            (
                Open::Stream(vec![terminal(StopReason::MaxTokens)]),
                OperationOutcome::Ok,
            ),
            (Open::Fail, OperationOutcome::ProviderError),
            (
                Open::Stream(vec![
                    StreamChunk::Error {
                        content: "boom".into(),
                    },
                    terminal(StopReason::EndTurn),
                ]),
                OperationOutcome::ProviderError,
            ),
            (Open::Stream(vec![text()]), OperationOutcome::Incomplete),
            (
                Open::Stream(vec![terminal(StopReason::Cancelled)]),
                OperationOutcome::Cancelled,
            ),
        ];
        for (index, (open, expected)) in cases.into_iter().enumerate() {
            let recorder = Arc::new(Recorder::default());
            let (fut, _rx) = turn(open, false, &recorder, true);
            fut.await;
            let spans = recorder.spans();
            assert_eq!(spans.len(), 1, "case {index}");
            assert_eq!(spans[0].0, "sess-1", "case {index}");
            assert_eq!(spans[0].1.outcome(), expected, "case {index}");
            assert_eq!(spans[0].1.validate(), Ok(()), "case {index}");
            assert_eq!(
                *held(&recorder.log),
                vec!["ledger", "span"],
                "case {index}: the span is appended after accounting"
            );
        }
    }

    #[tokio::test]
    async fn disabled_recording_records_nothing_and_still_runs() {
        let recorder = Arc::new(Recorder::default());
        let (fut, mut rx) = turn(
            Open::Stream(vec![terminal(StopReason::EndTurn)]),
            false,
            &recorder,
            false,
        );
        fut.await;
        assert!(recorder.spans().is_empty());
        assert_eq!(*held(&recorder.log), vec!["ledger"]);
        assert!(rx.try_recv().is_ok(), "the provider chunk was forwarded");
    }

    /// The one admission gate: a completion the provider never itself terminated with is a
    /// stream error followed by the runtime's inferred cancellation, never a finished reply.
    #[tokio::test]
    async fn an_inferred_completion_is_a_stream_error_never_a_finished_reply() {
        for reason in [
            StopReason::EndTurn,
            StopReason::ToolUse,
            StopReason::MaxTokens,
        ] {
            let recorder = Arc::new(Recorder::default());
            let (fut, mut rx) = turn(
                Open::Stream(vec![text(), StreamChunk::inferred_terminal(reason.clone())]),
                false,
                &recorder,
                true,
            );
            fut.await;
            let mut seen = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let AppEvent::ProviderChunk { chunk, .. } = event {
                    seen.push(chunk);
                }
            }
            assert!(
                seen.iter().any(|c| matches!(c, StreamChunk::Error { .. })),
                "{reason:?}: {seen:?}"
            );
            assert!(
                !seen.iter().any(StreamChunk::completes_reply),
                "{reason:?}: nothing completes the reply: {seen:?}"
            );
            let [.., last] = seen.as_slice() else {
                panic!("{seen:?}")
            };
            assert!(
                matches!(
                    last,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::Cancelled,
                        explicit_terminal: false
                    }
                ),
                "{reason:?}: the turn closes as an inferred cancellation: {seen:?}"
            );
            let spans = recorder.spans();
            assert_eq!(
                spans[0].1.outcome(),
                OperationOutcome::ProviderError,
                "{reason:?}"
            );
        }
    }

    /// A tool-use stop that carries no tool call lost the call: an error and an inferred
    /// cancellation, never a synthesized end of turn.
    #[tokio::test]
    async fn a_tool_use_stop_without_a_tool_call_is_incomplete() {
        let recorder = Arc::new(Recorder::default());
        let (fut, mut rx) = turn(
            Open::Stream(vec![terminal(StopReason::ToolUse)]),
            false,
            &recorder,
            true,
        );
        fut.await;
        assert_eq!(
            labels(&mut rx),
            ["done:ToolUse", "error", "done:Cancelled"],
            "no EndTurn is synthesized"
        );
    }

    /// A stream error after the provider's own terminal voids it: the tool call is never
    /// dispatched and no continuation is requested (a continuation would replay the script
    /// and add chunks), and a held end of turn is discarded, never published.
    #[tokio::test]
    async fn an_error_after_a_terminal_voids_the_terminal_and_dispatches_nothing() {
        for chunks in [
            vec![
                StreamChunk::ToolUse {
                    id: "t1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                },
                terminal(StopReason::ToolUse),
                StreamChunk::Error {
                    content: "read error".into(),
                },
            ],
            vec![
                text(),
                terminal(StopReason::EndTurn),
                StreamChunk::Error {
                    content: "read error".into(),
                },
            ],
        ] {
            let first = if matches!(chunks[0], StreamChunk::ToolUse { .. }) {
                "tool_use"
            } else {
                "text"
            };
            let recorder = Arc::new(Recorder::default());
            let (fut, mut rx) = turn(Open::Stream(chunks), false, &recorder, true);
            fut.await;
            assert_eq!(
                labels(&mut rx),
                [first, "error", "done:Cancelled"],
                "no tool result, no continuation, no published terminal"
            );
        }
    }

    #[tokio::test]
    async fn drop_during_the_stream_records_aborted_once() {
        let recorder = Arc::new(Recorder::default());
        let (fut, _rx) = turn(Open::Pending(vec![text()]), false, &recorder, true);
        assert!(fut.now_or_never().is_none(), "the stream never ends");
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].1.outcome(), OperationOutcome::Aborted);
        assert_eq!(
            *held(&recorder.log),
            vec!["span"],
            "one abort span, no ledger append"
        );
    }

    #[tokio::test]
    async fn drop_during_the_ledger_write_keeps_the_measured_outcome() {
        let recorder = Arc::new(Recorder::default());
        let (fut, _rx) = turn(
            Open::Stream(vec![terminal(StopReason::EndTurn)]),
            true,
            &recorder,
            true,
        );
        let mut fut = Box::pin(fut);
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending, "the ledger write is held open");
        // The append runs in its own task: let it enter the held write.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *held(&recorder.log),
            vec!["ledger"],
            "settlement has not finished, so no span yet"
        );
        drop(fut);
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].1.outcome(),
            OperationOutcome::Ok,
            "measured before accounting, not replaced by aborted"
        );
        assert_eq!(*held(&recorder.log), vec!["ledger", "span"]);
    }

    fn labels(rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::ProviderChunk { chunk, .. } = event {
                out.push(match chunk {
                    StreamChunk::Text { .. } => "text".to_string(),
                    StreamChunk::Error { .. } => "error".to_string(),
                    StreamChunk::Usage { .. } => "usage".to_string(),
                    StreamChunk::ToolUse { .. } => "tool_use".to_string(),
                    StreamChunk::ToolResult { .. } => "tool_result".to_string(),
                    StreamChunk::TurnComplete { stop_reason, .. } => {
                        format!("done:{stop_reason:?}")
                    }
                    _ => "other".to_string(),
                });
            }
        }
        out
    }

    /// A routed turn whose first usage snapshot precedes the terminal and whose
    /// final usage frame arrives `delay` after it; returns the settled rows.
    async fn rows_with_late_usage(delay: Duration) -> Vec<Row> {
        use crate::domain::models::ModelTarget;
        use crate::infrastructure::runtime::failover::{FailoverPlan, PlannedTarget};
        let recorder = Arc::new(Recorder::default());
        let provider: Arc<dyn StreamingProvider> = Arc::new(Scripted(Open::Late(
            vec![usage_chunk(5, 1), text(), terminal(StopReason::EndTurn)],
            delay,
            usage_chunk(7, 3),
        )));
        let plan = FailoverPlan::new(vec![PlannedTarget {
            target: ModelTarget::new("scripted", "test"),
            provider: Arc::clone(&provider),
            context_window: Some(100_000),
        }]);
        let (fut, _rx) = turn_routed(
            Wiring {
                provider,
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: None,
                cancel: CancellationToken::new(),
            },
            &recorder,
            false,
            TurnRoute::Failover(plan),
        );
        tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .expect("the turn settles");
        held(&recorder.rows).clone()
    }

    #[tokio::test]
    async fn a_usage_frame_inside_the_drain_deadline_is_the_calls_final_proved_usage() {
        assert_eq!(
            rows_with_late_usage(Duration::from_millis(5)).await,
            vec![(7, 3, Some(UsageProvenance::Observed))]
        );
    }

    // ── the daemon's daily cap (Story 26.11) ──────────────────────────

    type Events = Arc<parking_lot::Mutex<Vec<&'static str>>>;

    /// A ledger that says when the cap's funding read it, and reads empty.
    struct FundingLedger(Events);

    #[async_trait]
    impl UsageLedgerPort for FundingLedger {
        async fn append(&self, _: UsageLedgerEntry) -> Result<(), StorageError> {
            Ok(())
        }
        async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(Vec::new())
        }
        async fn read_since(
            &self,
            _: i64,
            _: crate::domain::ports::LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            self.0.lock().push("funded");
            Ok(Vec::new())
        }
    }

    /// A provider that says when it was opened and whether the turn forbade an ambiguous
    /// resend, and, as `router`, answers for the entry `serving`.
    struct Probe {
        id: &'static str,
        serving: Option<Arc<Probe>>,
        events: Events,
        resend_forbidden: Arc<parking_lot::Mutex<Vec<bool>>>,
        opened: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl StreamingProvider for Probe {
        async fn stream_completion(
            &self,
            _: Vec<Message>,
            _: CompletionOptions,
        ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
            self.events.lock().push("open");
            self.opened
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.resend_forbidden.lock().push(
                crate::adapters::provider::NO_AMBIGUOUS_RESEND
                    .try_with(|forbidden| *forbidden)
                    .unwrap_or(false),
            );
            Ok(Box::pin(
                futures::stream::iter(vec![
                    usage_chunk(5, 1),
                    text(),
                    terminal(StopReason::EndTurn),
                ])
                .map(tick)
                .chain(eof_tick()),
            ))
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            self.id.into()
        }
        fn delegate(&self, _: Option<&str>) -> Option<Arc<dyn StreamingProvider>> {
            self.serving
                .clone()
                .map(|serving| serving as Arc<dyn StreamingProvider>)
        }
        fn list_models(&self) -> Vec<ModelDescriptor> {
            vec![]
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: Duration::ZERO,
            })
        }
    }

    struct Capped {
        funding: Arc<DailyFunding>,
        events: Events,
        resend_forbidden: Arc<parking_lot::Mutex<Vec<bool>>>,
        opened: Arc<std::sync::atomic::AtomicUsize>,
        provider: Arc<dyn StreamingProvider>,
        _holds: tempfile::TempDir,
    }

    /// A daily cap of `limit_usd` over `pricing`, and a provider answering as `router` for the
    /// entry `serving` when `routed`.
    fn capped(
        limit_usd: f64,
        pricing: std::collections::HashMap<String, crate::domain::models::pricing::PricingConfig>,
        routed: bool,
    ) -> Capped {
        let events: Events = Arc::default();
        let resend_forbidden = Arc::default();
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let entry = |id, serving| Probe {
            id,
            serving,
            events: events.clone(),
            resend_forbidden: Arc::clone(&resend_forbidden),
            opened: opened.clone(),
        };
        let provider: Arc<dyn StreamingProvider> = if routed {
            Arc::new(entry("router", Some(Arc::new(entry("serving", None)))))
        } else {
            Arc::new(entry("plain", None))
        };
        let holds = tempfile::tempdir().unwrap();
        let mut config = crate::domain::models::AppConfig::default();
        config.pricing = pricing;
        config.budget.daily_limit_usd = Some(limit_usd);
        let funding = DailyFunding::new(
            Arc::new(arc_swap::ArcSwap::from_pointee(config)),
            Arc::new(FundingLedger(events.clone())),
            holds.path().to_path_buf(),
        );
        Capped {
            funding,
            events,
            resend_forbidden,
            opened,
            provider,
            _holds: holds,
        }
    }

    async fn run_capped(capped: &Capped, recorder: &Arc<Recorder>) {
        let (fut, _rx) = turn_with(
            Wiring {
                provider: capped.provider.clone(),
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: None,
                cancel: CancellationToken::new(),
            },
            recorder,
            false,
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            DAILY_FUNDING.scope(capped.funding.clone(), fut),
        )
        .await
        .expect("the turn ends");
    }

    fn cheap() -> std::collections::HashMap<String, crate::domain::models::pricing::PricingConfig> {
        crate::domain::services::cost_calculator::test_support::pricing(
            "test",
            0.0,
            1.0,
            0.0,
            Some(0.0),
        )
    }

    /// A capped parent funds one send: a request that may have been billed is never sent again
    /// on the original hold. The turn says so to the provider; an uncapped turn does not.
    #[tokio::test]
    async fn a_capped_parent_turn_forbids_an_ambiguous_resend() {
        let capped = capped(100.0, cheap(), false);
        run_capped(&capped, &Arc::new(Recorder::default())).await;
        assert_eq!(*capped.resend_forbidden.lock(), [true]);
        // The control: the same turn with no cap in force.
        let recorder = Arc::new(Recorder::default());
        let (fut, _rx) = turn_with(
            Wiring {
                provider: capped.provider.clone(),
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: None,
                cancel: CancellationToken::new(),
            },
            &recorder,
            false,
        );
        fut.await;
        assert_eq!(*capped.resend_forbidden.lock(), [true, false]);
    }

    /// A parent that reaches the provider through a router is priced by the entry that serves
    /// it. Here the serving entry's own tariff is dear and the model-only one cheap: priced as
    /// `router` (no tariff of its own) the request would fit, priced as `serving` it does not.
    #[tokio::test]
    async fn a_capped_parent_is_priced_by_its_serving_entry_not_the_router() {
        let mut pricing = cheap();
        pricing.insert(
            "serving/test".into(),
            crate::domain::models::pricing::PricingConfig {
                input_per_million: 0.0,
                output_per_million: 1_000_000.0,
                cache_creation_per_million: Some(0.0),
                cache_read_per_million: Some(0.0),
                reasoning_per_million: None,
            },
        );
        // max_tokens 10: $10 at the entry's tariff, a hundred-thousandth of a cent at the model's.
        let capped = capped(1.0, pricing, true);
        let recorder = Arc::new(Recorder::default());
        run_capped(&capped, &recorder).await;
        assert_eq!(
            capped.opened.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a request the serving entry's tariff does not fit was sent"
        );
        assert!(
            held(&recorder.rows).is_empty(),
            "a refused request wrote a row"
        );
    }

    /// The peer block's authority is decided again after the cap has funded the request, and
    /// nothing that can wait sits between that decision and the provider open.
    #[tokio::test]
    async fn a_peer_block_is_confirmed_after_funding_and_right_before_the_open() {
        struct Hook(Events, std::sync::atomic::AtomicBool);
        impl crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook for Hook {
            fn step_began(&self) {}
            fn step_ended(&self) {}
            fn take(
                &self,
                _: bool,
            ) -> Option<crate::infrastructure::runtime::tui_turn_lifecycle::ConversationInjection>
            {
                self.1
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                    .then(|| {
                        crate::infrastructure::runtime::tui_turn_lifecycle::ConversationInjection {
                            id: 1,
                            block: "peer block".into(),
                            marker: "m".into(),
                            own_results: false,
                        }
                    })
            }
            fn confirm(&self, _: u64) -> bool {
                self.0.lock().push("confirmed");
                true
            }
            fn staged(&self) -> bool {
                true
            }
            fn unsent(&self, _: u64) {}
            fn witness(&self, _: u64, _: crate::adapters::provider::request_evidence::Witness) {}
            fn settled(&self, _: u64, _: crate::adapters::provider::request_evidence::Witness) {}
        }
        let capped = capped(100.0, cheap(), false);
        let hook: Arc<
            dyn crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook,
        > = Arc::new(Hook(
            capped.events.clone(),
            std::sync::atomic::AtomicBool::new(true),
        ));
        let recorder = Arc::new(Recorder::default());
        crate::infrastructure::runtime::tui_turn_lifecycle::CONVERSATION
            .scope(hook, run_capped(&capped, &recorder))
            .await;
        assert_eq!(
            *capped.events.lock(),
            ["funded", "confirmed", "open"],
            "the recheck of the block's authority must be the last thing before the open"
        );
    }

    /// A capped parent whose stream's tail was cut off (the grace ran out with a snapshot in
    /// hand) is not proved: its row carries the worst case, not the snapshot.
    #[tokio::test]
    async fn a_capped_parents_late_usage_leaves_the_worst_case_charged() {
        let capped = capped(100.0, cheap(), false);
        let recorder = Arc::new(Recorder::default());
        let (fut, _rx) = turn(
            Open::Late(
                vec![usage_chunk(5, 1), text(), terminal(StopReason::EndTurn)],
                Duration::from_secs(30),
                usage_chunk(7, 3),
            ),
            false,
            &recorder,
            false,
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            DAILY_FUNDING.scope(capped.funding.clone(), fut),
        )
        .await
        .expect("the turn settles");
        let rows = held(&recorder.rows).clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, Some(UsageProvenance::Unknown));
        assert_eq!(
            rows[0].1, 10,
            "the worst case (max_tokens), not the snapshot"
        );
    }

    #[tokio::test]
    async fn a_usage_frame_after_the_drain_deadline_leaves_the_call_unproved() {
        let rows = rows_with_late_usage(Duration::from_secs(30)).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].2,
            Some(UsageProvenance::Unknown),
            "an earlier snapshot is never priced as final"
        );
    }

    /// Unrouted turns too: usage that arrives inside the terminal grace is the call's final
    /// usage and books normally; usage after it leaves the call unproved.
    #[tokio::test]
    async fn an_unrouted_turn_books_usage_inside_the_grace_and_not_after_it() {
        for (delay, expected) in [
            (Duration::from_millis(5), Some(UsageProvenance::Observed)),
            (Duration::from_secs(30), Some(UsageProvenance::Unknown)),
        ] {
            let recorder = Arc::new(Recorder::default());
            let (fut, _rx) = turn(
                Open::Late(
                    vec![usage_chunk(5, 1), text(), terminal(StopReason::EndTurn)],
                    delay,
                    usage_chunk(7, 3),
                ),
                false,
                &recorder,
                false,
            );
            tokio::time::timeout(Duration::from_secs(5), fut)
                .await
                .expect("the turn settles");
            let rows = held(&recorder.rows).clone();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].2, expected, "delay {delay:?}");
        }
    }

    /// A capped unrouted turn whose final usage arrives after the grace dispatches no tool
    /// and requests no continuation: the earlier snapshot is not the call's usage.
    #[tokio::test]
    async fn a_capped_unrouted_tool_turn_with_late_usage_dispatches_no_tool() {
        let recorder = Arc::new(Recorder::default());
        let provider: Arc<dyn StreamingProvider> = Arc::new(Scripted(Open::Late(
            vec![
                usage_chunk(5, 1),
                StreamChunk::ToolUse {
                    id: "t1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                },
                terminal(StopReason::ToolUse),
            ],
            Duration::from_secs(30),
            usage_chunk(7, 3),
        )));
        let (limit_tx, _limit_rx) = tokio::sync::oneshot::channel();
        let config = crate::domain::models::AppConfig {
            pricing: crate::domain::services::cost_calculator::test_support::pricing(
                "test", 2.0, 3.0, 1.0, None,
            ),
            ..crate::domain::models::AppConfig::default()
        };
        let ask = AskExecution::new(None, None, Some(1000.0), &config, limit_tx).unwrap();
        let (fut, mut rx) = turn_with(
            Wiring {
                provider,
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: Some(ask),
                cancel: CancellationToken::new(),
            },
            &recorder,
            false,
        );
        tokio::time::timeout(Duration::from_secs(8), fut)
            .await
            .expect("the turn stops");
        let mut tool_ran = false;
        while let Ok(event) = rx.try_recv() {
            tool_ran |= matches!(
                event,
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::ToolResult { .. },
                    ..
                }
            );
        }
        assert!(!tool_ran, "no tool is dispatched on unproved usage");
        let rows = held(&recorder.rows).clone();
        assert_eq!(rows.len(), 1, "one row, no second paid call");
        assert_ne!(
            rows[0].2,
            Some(UsageProvenance::Observed),
            "not booked as clean"
        );
    }

    #[tokio::test]
    async fn a_tool_response_with_unproved_usage_dispatches_no_tool() {
        use crate::domain::models::ModelTarget;
        use crate::infrastructure::runtime::failover::{FailoverPlan, PlannedTarget};
        let recorder = Arc::new(Recorder::default());
        let provider: Arc<dyn StreamingProvider> = Arc::new(Scripted(Open::Late(
            vec![
                StreamChunk::ToolUse {
                    id: "t1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                },
                terminal(StopReason::ToolUse),
            ],
            Duration::from_secs(30),
            usage_chunk(7, 3),
        )));
        let plan = FailoverPlan::new(vec![PlannedTarget {
            target: ModelTarget::new("scripted", "test"),
            provider: Arc::clone(&provider),
            context_window: Some(100_000),
        }]);
        let (fut, mut rx) = turn_routed(
            Wiring {
                provider,
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: None,
                cancel: CancellationToken::new(),
            },
            &recorder,
            false,
            TurnRoute::Failover(plan),
        );
        tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .expect("the turn stops");
        let mut stopped = false;
        let mut tool_ran = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::SystemNotice { message, .. } => {
                    stopped |= crate::domain::models::failover::is_failover_notice(&message);
                }
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::ToolResult { .. },
                    ..
                } => tool_ran = true,
                _ => {}
            }
        }
        assert!(stopped, "a body-free stop notice is shown");
        assert!(!tool_ran, "no tool is dispatched on unproved usage");
        assert_eq!(
            held(&recorder.rows).len(),
            1,
            "one unproved row, no second call"
        );
    }

    #[test]
    fn trimming_carries_the_dropped_first_user_prefix_to_the_survivor() {
        let message = |role: MessageRole, content: String, prefix: Option<&str>| Message {
            role,
            content,
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: prefix.map(str::to_owned),
            reasoning_content: None,
            provider_replay: vec![],
        };
        let history = vec![
            message(MessageRole::User, "first".into(), Some("PLAN")),
            message(MessageRole::Assistant, "x".repeat(48_000), None),
            message(MessageRole::User, "latest".into(), Some("CTX")),
        ];
        let probe = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: String::new(),
            max_tokens: 0,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::<ToolDefinition>::new(),
        };
        let (fitted, _, trimmed) = fit_destination(history, &probe, 8192, 8192, 0);
        assert!(trimmed);
        assert_eq!(fitted.len(), 1);
        assert_eq!(fitted[0].context_prefix.as_deref(), Some("PLAN\n\nCTX"));
    }

    #[tokio::test]
    async fn a_routed_turn_settles_and_releases_its_terminal_without_waiting_for_eof() {
        use crate::domain::models::ModelTarget;
        use crate::infrastructure::runtime::failover::{FailoverPlan, PlannedTarget};
        let recorder = Arc::new(Recorder::default());
        // The stream never ends after its TurnComplete (an HTTP body waiting for EOF).
        let provider: Arc<dyn StreamingProvider> = Arc::new(Scripted(Open::Pending(vec![
            text(),
            terminal(StopReason::EndTurn),
        ])));
        let plan = FailoverPlan::new(vec![PlannedTarget {
            target: ModelTarget::new("scripted", "test"),
            provider: Arc::clone(&provider),
            context_window: Some(100_000),
        }]);
        let (fut, mut rx) = turn_routed(
            Wiring {
                provider,
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Open,
                ask: None,
                cancel: CancellationToken::new(),
            },
            &recorder,
            true,
            TurnRoute::Failover(plan),
        );
        tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .expect("the turn settles without waiting for stream EOF");
        assert_eq!(*held(&recorder.log), vec!["ledger", "span"]);
        assert_eq!(labels(&mut rx), vec!["text", "done:EndTurn"]);
    }

    async fn poll_once(fut: &mut std::pin::Pin<Box<impl Future<Output = ()>>>) -> bool {
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())).await
    }

    /// Every provider-visible event of a turn, or what was visible when the
    /// first poll stopped at a held ledger write.
    async fn visible(open: Open, ledger_hold: bool, recording: bool) -> (Vec<String>, bool) {
        let recorder = Arc::new(Recorder::default());
        let (fut, mut rx) = turn(open, ledger_hold, &recorder, recording);
        let mut fut = Box::pin(fut);
        let pending = poll_once(&mut fut).await;
        let seen = labels(&mut rx);
        drop(fut);
        (seen, pending)
    }

    #[tokio::test]
    async fn provider_result_is_identical_with_and_without_recording() {
        let late_error = StreamChunk::Error {
            content: "late".into(),
        };
        let scripts = [
            Open::Stream(vec![text(), terminal(StopReason::EndTurn)]),
            Open::Stream(vec![terminal(StopReason::MaxTokens)]),
            Open::Stream(vec![terminal(StopReason::Cancelled)]),
            Open::Stream(vec![terminal(StopReason::EndTurn), late_error.clone()]),
            Open::Stream(vec![late_error, terminal(StopReason::EndTurn)]),
            Open::Stream(vec![
                terminal(StopReason::EndTurn),
                terminal(StopReason::EndTurn),
            ]),
            Open::Stream(vec![text()]),
            Open::Pending(vec![terminal(StopReason::EndTurn)]),
            Open::Fail,
        ];
        for (index, script) in scripts.into_iter().enumerate() {
            for ledger_hold in [false, true] {
                let plain = visible(script.clone(), ledger_hold, false).await;
                let recorded = visible(script.clone(), ledger_hold, true).await;
                assert_eq!(
                    recorded, plain,
                    "script {index}, held ledger {ledger_hold}: opt-in must not change \
                     what the provider stream shows or whether the turn finishes"
                );
            }
        }
    }

    #[tokio::test]
    async fn held_ledger_shows_the_unchanged_completion() {
        let (seen, pending) = visible(
            Open::Stream(vec![text(), terminal(StopReason::EndTurn)]),
            true,
            true,
        )
        .await;
        assert!(pending, "the ledger write is held open");
        assert_eq!(seen, vec!["text", "done:EndTurn"]);
    }

    /// The span end is frozen after stream EOF and by the ledger append's
    /// first poll; the span is recorded only after that append completes.
    ///
    /// Mechanics: `span_now` reads a controlled per-thread clock that moves
    /// only when told to. A `#[tokio::test]` runs on one current-thread
    /// runtime, so the whole turn is polled on the test's thread and the
    /// scoped thread-local clock sees every read. The provider advances it
    /// `STREAM_OPEN` when the stream opens (after the span starts),
    /// `TERMINAL_CHUNK` when the terminal chunk is yielded and `STREAM_EOF`
    /// at the poll that finds the stream finished; the ledger advances it
    /// `ACCOUNTING_START` on entry; the test advances it `HELD` while the
    /// write is held. `run_turn_recorded` drains to end-of-stream, so it
    /// yields an end - start of exactly `STREAM_OPEN + TERMINAL_CHUNK +
    /// STREAM_EOF` only if the end was read after stream EOF but no later
    /// than the ledger append's entry. Earlier reads miss `STREAM_EOF` (at
    /// the terminal chunk), `TERMINAL_CHUNK` too (after the open only), or
    /// everything (before the open); a read once the append has been entered
    /// adds `ACCOUNTING_START`, and at or after release adds `HELD` as well.
    /// The clock is flat between EOF and the append's first poll, so other
    /// synchronous work in that window is not ordered by this test; it
    /// proves the freeze happens by append entry and that the span is
    /// recorded only after the held append completes.
    #[tokio::test]
    async fn span_end_is_measured_before_the_held_ledger_is_released() {
        let _clock = controlled_clock::install();
        let recorder = Arc::new(Recorder::default());
        let release = Arc::new(tokio::sync::Notify::new());
        let (fut, _rx) = turn_with(
            Wiring {
                provider: Arc::new(Scripted(Open::Stream(vec![
                    text(),
                    terminal(StopReason::EndTurn),
                ]))),
                security: Arc::new(crate::adapters::noop::NoOpSecurity),
                tools: Arc::new(crate::adapters::noop::NoOpToolSet),
                gate: Gate::Until(release.clone()),
                ask: None,
                cancel: CancellationToken::new(),
            },
            &recorder,
            true,
        );
        let mut fut = Box::pin(fut);
        assert!(poll_once(&mut fut).await, "the ledger write is held open");
        // The append runs in its own task: let it enter the held write.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *held(&recorder.log),
            vec!["ledger"],
            "accounting was entered and is held"
        );
        assert!(
            recorder.spans().is_empty(),
            "no span while settlement is held"
        );
        controlled_clock::advance(HELD);
        assert!(recorder.spans().is_empty(), "time passing records nothing");
        release.notify_one();
        fut.await;
        assert_eq!(
            *held(&recorder.log),
            vec!["ledger", "released", "span"],
            "the span is appended after the accounting write is released"
        );
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1);
        let span = &spans[0].1;
        assert_eq!(span.outcome(), OperationOutcome::Ok);
        assert_eq!(span.validate(), Ok(()));
        assert_eq!(
            span.end_unix_nano() - span.start_unix_nano(),
            u64::try_from((STREAM_OPEN + TERMINAL_CHUNK + STREAM_EOF).as_nanos()).unwrap(),
            "the span ends after stream EOF and by ledger-append entry"
        );
    }

    // ── scripted multi-call turns over the real ask limits ─────────────

    /// Plays one script per provider call and counts the calls. Only message
    /// counts are kept, never message text.
    struct Sequence {
        scripts: Mutex<std::collections::VecDeque<Open>>,
        message_counts: Mutex<Vec<usize>>,
        reasonings: Mutex<Vec<crate::domain::models::Reasoning>>,
    }

    impl Sequence {
        fn new(scripts: Vec<Open>) -> Self {
            Self {
                scripts: Mutex::new(scripts.into()),
                message_counts: Mutex::new(Vec::new()),
                reasonings: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StreamingProvider for Sequence {
        async fn stream_completion(
            &self,
            messages: Vec<Message>,
            options: CompletionOptions,
        ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
            held(&self.message_counts).push(messages.len());
            held(&self.reasonings).push(options.reasoning);
            let next = held(&self.scripts).pop_front();
            match next {
                Some(open) => Scripted(open).stream_completion(messages, options).await,
                None => Err(ProviderError::ConnectionFailed("script exhausted".into())),
            }
        }

        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }

        fn provider_id(&self) -> String {
            "scripted".into()
        }

        fn list_models(&self) -> Vec<ModelDescriptor> {
            vec![]
        }

        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: Duration::ZERO,
            })
        }
    }

    /// Allows everything without asking, so a scripted tool call never waits
    /// for an approval.
    struct YoloSecurity;

    #[async_trait]
    impl SecurityPort for YoloSecurity {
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

        fn current_mode(&self) -> crate::domain::models::PermissionMode {
            crate::domain::models::PermissionMode::Yolo
        }

        fn set_mode(&self, _mode: crate::domain::models::PermissionMode) {}
    }

    /// A `Read` tool that always succeeds with a fixed word.
    struct ReadTools;

    #[async_trait]
    impl ToolSetPort for ReadTools {
        fn available_tools(&self) -> Vec<ToolDefinition> {
            vec![ToolDefinition {
                name: "Read".into(),
                description: "read".into(),
                input_schema: serde_json::json!({}),
                parallel_safe: false,
            }]
        }

        async fn execute(
            &self,
            _tool_name: &str,
            _input: serde_json::Value,
            _cancel: CancellationToken,
        ) -> Result<crate::domain::models::ToolResult, crate::domain::errors::ToolError> {
            Ok(crate::domain::models::ToolResult {
                tool_use_id: String::new(),
                content: "ok".into(),
                is_error: false,
                images: vec![],
            })
        }
    }

    #[derive(Clone, Copy)]
    struct Limits {
        max_turns: Option<u64>,
        max_duration: Option<Duration>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Interrupt {
        Never,
        /// Cancelled before the turn starts.
        Before,
        /// Cancelled once the first provider call is open and waiting.
        WhilePending,
    }

    struct Run {
        frames: Vec<String>,
        rows: Vec<Row>,
        message_counts: Vec<usize>,
        spans: Vec<(String, ProviderSpan)>,
        log: Vec<&'static str>,
        stop: Option<AskLimitReason>,
        reasonings: Vec<crate::domain::models::Reasoning>,
    }

    impl Run {
        /// Everything a client or the accounting can observe. Recording must
        /// not change any of it.
        fn observable(&self) -> (Vec<String>, Vec<Row>, Vec<usize>, Option<AskLimitReason>) {
            (
                self.frames.clone(),
                self.rows.clone(),
                self.message_counts.clone(),
                self.stop,
            )
        }
    }

    fn usage(input: u32, output: u32) -> UsageInfo {
        UsageInfo {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: true,
        }
    }

    fn usage_chunk(input: u32, output: u32) -> StreamChunk {
        StreamChunk::Usage {
            usage: usage(input, output),
            session_id: None,
        }
    }

    fn read_call() -> StreamChunk {
        StreamChunk::ToolUse {
            id: "t1".into(),
            name: "Read".into(),
            input: serde_json::json!({ "file_path": "f.txt" }),
        }
    }

    async fn run(
        scripts: Vec<Open>,
        limits: Option<Limits>,
        interrupt: Interrupt,
        recording: bool,
    ) -> Run {
        let recorder = Arc::new(Recorder::default());
        let provider = Arc::new(Sequence::new(scripts));
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let ask = limits.and_then(|limits| {
            AskExecution::new(
                limits.max_turns.and_then(NonZeroU64::new),
                limits.max_duration,
                None,
                &crate::domain::models::AppConfig::default(),
                stop_tx,
            )
        });
        let cancel = CancellationToken::new();
        if interrupt == Interrupt::Before {
            cancel.cancel();
        }
        let (fut, mut rx) = turn_with(
            Wiring {
                provider: provider.clone(),
                security: Arc::new(YoloSecurity),
                tools: Arc::new(ReadTools),
                gate: Gate::Open,
                ask,
                cancel: cancel.clone(),
            },
            &recorder,
            recording,
        );
        let mut fut = Box::pin(fut);
        if interrupt == Interrupt::WhilePending {
            assert!(poll_once(&mut fut).await, "the provider call is still open");
            cancel.cancel();
        }
        tokio::time::timeout(Duration::from_secs(30), fut)
            .await
            .expect("the turn finishes");
        let frames = labels(&mut rx);
        let rows = held(&recorder.rows).clone();
        let log = held(&recorder.log).clone();
        let message_counts = held(&provider.message_counts).clone();
        let reasonings = held(&provider.reasonings).clone();
        Run {
            reasonings,
            frames,
            rows,
            message_counts,
            spans: recorder.spans(),
            log,
            stop: stop_rx.try_recv().ok().map(|stop| stop.reason),
        }
    }

    /// A provider retry inside one stream, then a verified tool continuation
    /// that makes a second provider call.
    fn retry_then_tool_continuation() -> Vec<Open> {
        vec![
            Open::Stream(vec![
                StreamChunk::AccountingRetry {
                    usage: Some(usage(10, 1)),
                },
                usage_chunk(20, 2),
                read_call(),
                terminal(StopReason::ToolUse),
            ]),
            Open::Stream(vec![
                usage_chunk(5, 1),
                text(),
                terminal(StopReason::EndTurn),
            ]),
        ]
    }

    #[tokio::test]
    async fn story22_1a_k6_every_request_of_a_tool_loop_carries_the_turns_effort() {
        let run = run(
            retry_then_tool_continuation(),
            None,
            Interrupt::Never,
            false,
        )
        .await;
        use crate::domain::models::{Effort, Reasoning};
        assert_eq!(
            run.reasonings,
            [Reasoning::Effort(Effort::High); 2],
            "a tool continuation is a second request of the same turn"
        );
    }

    #[tokio::test]
    async fn a_retry_stays_inside_one_span_and_a_tool_continuation_starts_another() {
        let observed = Some(UsageProvenance::Observed);
        let unknown = Some(UsageProvenance::Unknown);
        // A limited call settles the abandoned attempt exactly (10 + 20 in): proved
        // usage of an abandoned attempt is summed, never dropped (Story 23.6 M12).
        // The summing is for limited and routed calls only: an unlimited, unrouted
        // call keeps its display amount and is Unknown after an abandoned attempt.
        let cases = [
            (
                Some(Limits {
                    max_turns: Some(3),
                    max_duration: None,
                }),
                [(30, 3, observed), (5, 1, observed)],
            ),
            (None, [(20, 2, unknown), (5, 1, observed)]),
        ];
        for (index, (limits, rows)) in cases.into_iter().enumerate() {
            let recorded = run(
                retry_then_tool_continuation(),
                limits,
                Interrupt::Never,
                true,
            )
            .await;
            let plain = run(
                retry_then_tool_continuation(),
                limits,
                Interrupt::Never,
                false,
            )
            .await;
            assert_eq!(
                recorded.frames,
                [
                    "usage",
                    "tool_use",
                    "done:ToolUse",
                    "tool_result",
                    "usage",
                    "text",
                    "done:EndTurn"
                ],
                "case {index}: no retry marker or accounting chunk is a frame"
            );
            assert_eq!(recorded.rows, rows, "case {index}: one row per call");
            assert_eq!(
                recorded.message_counts,
                vec![1, 3],
                "case {index}: the continuation carries the tool exchange"
            );
            assert_eq!(
                recorded.log,
                vec!["ledger", "span", "ledger", "span"],
                "case {index}: each span follows its own accounting"
            );
            assert_eq!(recorded.spans.len(), 2, "case {index}: one span per call");
            for (session, span) in &recorded.spans {
                assert_eq!(session, "sess-1", "case {index}");
                assert_eq!(span.outcome(), OperationOutcome::Ok, "case {index}");
                assert_eq!(span.validate(), Ok(()), "case {index}");
            }
            assert_ne!(recorded.spans[0].1.span_id(), recorded.spans[1].1.span_id());
            assert_ne!(
                recorded.spans[0].1.trace_id(),
                recorded.spans[1].1.trace_id()
            );
            assert!(plain.spans.is_empty(), "case {index}");
            assert_eq!(plain.observable(), recorded.observable(), "case {index}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_call_is_one_cancelled_span_and_writes_no_ledger_row() {
        let limits = Some(Limits {
            max_turns: Some(2),
            max_duration: None,
        });
        let script = || vec![Open::Pending(vec![text()])];
        let recorded = run(script(), limits, Interrupt::WhilePending, true).await;
        let plain = run(script(), limits, Interrupt::WhilePending, false).await;
        assert_eq!(recorded.frames, ["text"]);
        assert!(recorded.rows.is_empty(), "an interrupted unproved call");
        assert_eq!(recorded.message_counts, vec![1]);
        assert_eq!(recorded.log, vec!["span"]);
        assert_eq!(recorded.spans.len(), 1);
        assert_eq!(recorded.spans[0].1.outcome(), OperationOutcome::Cancelled);
        assert_eq!(recorded.spans[0].1.validate(), Ok(()));
        assert!(plain.spans.is_empty());
        assert_eq!(plain.observable(), recorded.observable());
    }

    #[tokio::test(start_paused = true)]
    async fn an_elapsed_deadline_is_one_deadline_span_on_the_virtual_clock() {
        let limits = Some(Limits {
            max_turns: None,
            max_duration: Some(Duration::from_secs(1)),
        });
        let script = || vec![Open::Pending(vec![text()])];
        let recorded = run(script(), limits, Interrupt::Never, true).await;
        let plain = run(script(), limits, Interrupt::Never, false).await;
        assert_eq!(recorded.frames, ["text"]);
        assert!(recorded.rows.is_empty());
        assert_eq!(recorded.log, vec!["span"]);
        assert_eq!(recorded.stop, Some(AskLimitReason::MaxDuration));
        assert_eq!(recorded.spans.len(), 1);
        assert_eq!(recorded.spans[0].1.outcome(), OperationOutcome::Deadline);
        assert_eq!(recorded.spans[0].1.validate(), Ok(()));
        assert!(plain.spans.is_empty());
        assert_eq!(plain.observable(), recorded.observable());
    }

    #[tokio::test]
    async fn a_call_the_limits_never_admit_has_no_span_ledger_row_or_provider_call() {
        let cases = [
            (
                Limits {
                    max_turns: Some(2),
                    max_duration: None,
                },
                Interrupt::Before,
                None,
            ),
            (
                Limits {
                    max_turns: None,
                    max_duration: Some(Duration::ZERO),
                },
                Interrupt::Never,
                Some(AskLimitReason::MaxDuration),
            ),
        ];
        for (index, (limits, interrupt, stop)) in cases.into_iter().enumerate() {
            let script = || vec![Open::Stream(vec![terminal(StopReason::EndTurn)])];
            let recorded = run(script(), Some(limits), interrupt, true).await;
            let plain = run(script(), Some(limits), interrupt, false).await;
            assert!(recorded.message_counts.is_empty(), "case {index}: no call");
            assert!(recorded.spans.is_empty(), "case {index}: no span");
            assert!(recorded.log.is_empty(), "case {index}: no ledger row");
            assert!(recorded.frames.is_empty(), "case {index}");
            assert_eq!(recorded.stop, stop, "case {index}");
            assert_eq!(plain.observable(), recorded.observable(), "case {index}");
        }
    }

    #[tokio::test]
    async fn a_continuation_the_turn_limit_denies_leaves_exactly_one_span() {
        let limits = Some(Limits {
            max_turns: Some(1),
            max_duration: None,
        });
        let script = || {
            vec![
                Open::Stream(vec![
                    usage_chunk(7, 1),
                    read_call(),
                    terminal(StopReason::ToolUse),
                ]),
                Open::Stream(vec![terminal(StopReason::EndTurn)]),
            ]
        };
        let recorded = run(script(), limits, Interrupt::Never, true).await;
        let plain = run(script(), limits, Interrupt::Never, false).await;
        assert_eq!(recorded.frames, ["usage", "tool_use", "done:ToolUse"]);
        assert_eq!(
            recorded.message_counts,
            vec![1],
            "the denied call never reached the provider"
        );
        assert_eq!(recorded.rows, [(7, 1, Some(UsageProvenance::Observed))]);
        assert_eq!(recorded.log, vec!["ledger", "span"]);
        assert_eq!(recorded.stop, Some(AskLimitReason::MaxTurns));
        assert_eq!(recorded.spans.len(), 1);
        assert_eq!(recorded.spans[0].1.outcome(), OperationOutcome::Ok);
        assert!(plain.spans.is_empty());
        assert_eq!(plain.observable(), recorded.observable());
    }
}

#[cfg(test)]
mod unsettled_receipt_tests {
    use std::sync::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test fixture, never held across .await

    use async_trait::async_trait;

    use super::*;
    use crate::domain::errors::StorageError;
    use crate::domain::models::router::ModelTier;
    use crate::domain::ports::LedgerReadMode;

    #[derive(Default)]
    struct Rows(Mutex<Vec<UsageLedgerEntry>>); // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test fixture, never held across .await

    #[async_trait]
    impl UsageLedgerPort for Rows {
        async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
            self.0.lock().unwrap().push(entry);
            Ok(())
        }
        async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(vec![])
        }
        async fn read_since(
            &self,
            _: i64,
            _: LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(vec![])
        }
    }

    fn template() -> UsageLedgerEntry {
        UsageLedgerEntry {
            child: None,
            timestamp_ms: 0,
            session_id: "s".into(),
            conversation_id: "c".into(),
            provider_id: "p".into(),
            model: "m".into(),
            tier: ModelTier::Flagship,
            step_kind: None,
            escalation_reason: EscalationReason::None,
            usage: TokenUsage {
                tokens_in: 0,
                tokens_out: 0,
                parent_ctx: 0,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            },
            provenance: Some(UsageProvenance::Unknown),
        }
    }

    #[tokio::test]
    async fn an_abandoned_admitted_call_still_gets_an_unknown_row() {
        let rows = Arc::new(Rows::default());
        let ledger: Arc<dyn UsageLedgerPort> = rows.clone();
        let mut guard = UnsettledReceipt::new(Arc::clone(&ledger), template());
        guard.armed = true;
        drop(guard);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let written = rows.0.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].provenance, Some(UsageProvenance::Unknown));
        assert!(written[0].timestamp_ms > 0);
    }

    #[tokio::test]
    async fn a_settled_or_unadmitted_call_writes_no_second_row() {
        let rows = Arc::new(Rows::default());
        let ledger: Arc<dyn UsageLedgerPort> = rows.clone();
        drop(UnsettledReceipt::new(Arc::clone(&ledger), template()));
        let mut guard = UnsettledReceipt::new(Arc::clone(&ledger), template());
        guard.armed = true;
        let entry = guard.take();
        append_owned(&ledger, entry).await.unwrap();
        drop(guard);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(rows.0.lock().unwrap().len(), 1);
    }
}

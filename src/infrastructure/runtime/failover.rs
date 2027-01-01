//! Story 23.6 — one turn's route, resolved to live providers before any request.
//!
//! [`TurnRoute::resolve`] turns the operator-owned [`FailoverConfig`] into a
//! [`FailoverPlan`]: the primary target followed by its permitted alternatives,
//! each pinned to *its own* provider handle (`StreamingProvider::delegate`), so
//! the destination's credential and origin — and only those — serve it. Nothing
//! here sends a request: windows and capabilities come from catalogues the
//! providers already hold, never from a probe.
//!
//! The turn loop owns the cursor (one monotonically advancing index per turn)
//! and asks [`FailoverPlan::next`] after each settled failed open.

use std::sync::Arc;

use futures::stream::BoxStream;

use crate::domain::errors::ProviderError;
use crate::domain::events::AppEvent;
use crate::domain::models::failover::{
    ChildRoute, Decision, StopCause, SwitchReason, decide, render_stop, render_switch,
};
use crate::domain::models::local_trace::{OperationOutcome, ProviderSpan};
use crate::domain::models::provider::ModelCapability;
use crate::domain::models::{
    ChildAttribution, CompletionOptions, EscalationReason, FailoverConfig, Message, ModelTarget,
    ModelTier, NoticeLevel, StreamChunk, TokenUsage, UsageInfo, UsageLedgerEntry, UsageProvenance,
};
use crate::domain::ports::local_trace::{TraceRecorder, warn_recording_failed_once};
use crate::domain::ports::{StreamingProvider, UsageLedgerPort};

use crate::infrastructure::subagent::{ChildSpend, DailyGrant, Reservation};

use super::event_bus::EventBus;

/// One candidate: its target, its own provider handle and its model's window.
#[derive(Clone)]
pub struct PlannedTarget {
    pub target: ModelTarget,
    pub provider: Arc<dyn StreamingProvider>,
    /// `None` when neither the provider's catalogue nor its defaults know it.
    pub context_window: Option<u32>,
}

/// The primary target and its permitted alternatives, in order.
#[derive(Clone)]
pub struct FailoverPlan {
    targets: Vec<PlannedTarget>,
}

impl FailoverPlan {
    /// A plan over already pinned targets; the first is the primary.
    pub fn new(targets: Vec<PlannedTarget>) -> Self {
        Self { targets }
    }
}

/// What the turn loop does with one settled failed open.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Switch(SwitchReason),
    Stop(StopCause),
}

/// How one turn dispatches.
pub enum TurnRoute {
    /// No route: the turn runs on the router's active provider exactly as before.
    Single,
    Failover(FailoverPlan),
    /// The route cannot be honoured; the turn ends before any request with this
    /// body-free notice text.
    Refused(String),
}

/// The context window of `model` on `provider`; `None` when unknown.
pub fn model_window(provider: &dyn StreamingProvider, model: &str) -> Option<u32> {
    provider
        .list_models()
        .into_iter()
        .find(|descriptor| descriptor.model_id == model)
        .map(|descriptor| descriptor.context_window)
        .filter(|window| *window > 0)
        .or_else(|| {
            provider
                .default_context_window(model)
                .filter(|window| *window > 0)
        })
}

/// A conservative size of what one request would carry: four characters a
/// token, a fixed amount per image. Used only to refuse a request that cannot
/// fit a destination, never to price anything.
pub fn estimated_request_tokens(messages: &[Message], options: &CompletionOptions) -> usize {
    const IMAGE_TOKENS: usize = 1_600;
    let mut chars = options.system_prompt.len();
    let mut images = 0usize;
    for message in messages {
        chars += message.content.len()
            + message.context_prefix.as_ref().map_or(0, String::len)
            + message.reasoning_content.as_ref().map_or(0, String::len);
        images += message.images.len();
        for item in &message.provider_replay {
            chars += serde_json::to_string(item).map_or(usize::MAX / 8, |text| text.len());
        }
        for result in &message.tool_results {
            chars += result.content.len();
            images += result.images.len();
        }
        for call in &message.tool_uses {
            chars += call.name.len() + call.input.to_string().len();
        }
    }
    for tool in &options.tools {
        chars += tool.name.len() + tool.description.len() + tool.input_schema.to_string().len();
    }
    // Fail closed on estimation error: one token per three bytes (not four), and
    // provider replay items — which ride the request — count by serialized size.
    chars.div_ceil(3) + images * IMAGE_TOKENS
}

/// Resolve `targets` to pinned providers. Fails — before any request — on a
/// provider entry that is not built (disabled, signed out, missing credential),
/// a credential the entry's own catalogue marks rejected, or a model positively
/// known not to support the tool use this request needs. The destination's
/// credential is never borrowed from another entry: a missing one is a refusal.
pub fn plan_targets(
    provider: &dyn StreamingProvider,
    targets: &[ModelTarget],
    tools_needed: bool,
) -> Result<Vec<PlannedTarget>, String> {
    plan_targets_with(provider, targets, tools_needed, false)
}

/// [`plan_targets`]; with `require_listed` (a money-capped run) an alternative's
/// window must come from its own catalogue or configuration: an adapter's
/// variant default for an unlisted model is not evidence and leaves the window
/// unknown, so a switch to it is refused.
pub fn plan_targets_with(
    provider: &dyn StreamingProvider,
    targets: &[ModelTarget],
    tools_needed: bool,
    require_listed: bool,
) -> Result<Vec<PlannedTarget>, String> {
    let mut planned = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        let Some(delegate) = provider.delegate(Some(&target.provider)) else {
            return Err(format!(
                "provider entry '{}' is not available (disabled, not signed in, or its \
                 credential is missing)",
                target.provider
            ));
        };
        let catalogue = delegate.list_models();
        let descriptor = catalogue
            .iter()
            .find(|descriptor| descriptor.model_id == target.model);
        if descriptor.is_some_and(|descriptor| descriptor.stale) {
            return Err(format!(
                "the credential of provider entry '{}' was rejected; sign in again",
                target.provider
            ));
        }
        // An alternative must PROVE tool support from its own catalogue: an absent
        // descriptor is not evidence (the primary keeps its legacy behaviour).
        if tools_needed
            && (index > 0 || descriptor.is_some())
            && !descriptor.is_some_and(|descriptor| {
                descriptor.capabilities.contains(&ModelCapability::ToolUse)
            })
        {
            return Err(format!(
                "{target} is not proven to support the tool use this turn needs"
            ));
        }
        let context_window = if require_listed && index > 0 {
            descriptor
                .map(|descriptor| descriptor.context_window)
                .filter(|window| *window > 0)
        } else {
            model_window(delegate.as_ref(), &target.model)
        };
        planned.push(PlannedTarget {
            target: target.clone(),
            provider: delegate,
            context_window,
        });
    }
    Ok(planned)
}

impl FailoverPlan {
    pub fn targets(&self) -> &[PlannedTarget] {
        &self.targets
    }

    /// The smallest window any candidate is known to have: assembling the
    /// request to it fits every candidate, so a larger primary's budget never
    /// justifies an oversized request to its alternative.
    pub fn min_window(&self) -> Option<u32> {
        self.targets
            .iter()
            .filter_map(|planned| planned.context_window)
            .min()
    }

    /// The decision after the attempt at `cursor` failed to open with `error`.
    /// `latched` is the irreversible "output or a tool effect already happened"
    /// bit. A switch is granted only to a candidate whose window is known and
    /// holds this request; otherwise the turn stops before sending to it.
    pub fn next(
        &self,
        cursor: usize,
        error: &ProviderError,
        latched: bool,
        messages: &[Message],
        options: &CompletionOptions,
    ) -> Next {
        let has_next = cursor + 1 < self.targets.len();
        match decide(error, has_next, latched) {
            Decision::Stop(cause) => Next::Stop(cause),
            Decision::Switch(reason) => match self.targets[cursor + 1].context_window {
                None => Next::Stop(StopCause::Refused(
                    "its context window cannot be established",
                )),
                Some(window)
                    if estimated_request_tokens(messages, options)
                        + options.max_tokens as usize
                        > window as usize =>
                {
                    Next::Stop(StopCause::Refused(
                        "the request does not fit its context window",
                    ))
                }
                Some(_) => Next::Switch(reason),
            },
        }
    }
}

impl TurnRoute {
    /// The route of a turn that starts on the router's active provider with
    /// `model`. Only a route keyed by exactly that `(provider entry, model)`
    /// pair applies; every other turn is [`TurnRoute::Single`].
    pub fn resolve(
        config: &FailoverConfig,
        provider: &dyn StreamingProvider,
        model: &str,
        tools_needed: bool,
    ) -> Self {
        Self::resolve_capped(config, provider, model, tools_needed, false)
    }

    /// [`TurnRoute::resolve`] for a run under a money cap (see [`plan_targets_with`]).
    pub fn resolve_capped(
        config: &FailoverConfig,
        provider: &dyn StreamingProvider,
        model: &str,
        tools_needed: bool,
        capped: bool,
    ) -> Self {
        if config.routes.is_empty() {
            return Self::Single;
        }
        let Some(active) = provider.delegate(None) else {
            return Self::Single;
        };
        let primary = ModelTarget::new(active.provider_id(), model);
        let chain = config.chain_for(&primary);
        if chain.len() < 2 {
            return Self::Single;
        }
        match plan_targets_with(provider, &chain, tools_needed, capped) {
            Ok(targets) => Self::Failover(FailoverPlan { targets }),
            Err(reason) => Self::Refused(format!(
                "{}: {reason}.",
                crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
            )),
        }
    }

    /// Fail closed where the surface cannot enforce the configured spend limit
    /// at a replacement admission: keep the pinned primary, drop the alternatives.
    #[must_use]
    pub fn pinned(self) -> Self {
        match self {
            Self::Failover(mut plan) => {
                plan.targets.truncate(1);
                Self::Failover(plan)
            }
            other => other,
        }
    }

    /// The window to bound assembly and catalog exposure by, when a route
    /// decides it.
    pub fn min_window(&self) -> Option<u32> {
        match self {
            Self::Failover(plan) => plan.min_window(),
            Self::Single | Self::Refused(_) => None,
        }
    }
}

fn add_usage(a: &UsageInfo, b: &UsageInfo) -> UsageInfo {
    let add = |x: Option<u32>, y: Option<u32>| match (x, y) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0).saturating_add(y.unwrap_or(0))),
    };
    UsageInfo {
        input_tokens: a.input_tokens.saturating_add(b.input_tokens),
        output_tokens: a.output_tokens.saturating_add(b.output_tokens),
        cache_creation_input_tokens: add(
            a.cache_creation_input_tokens,
            b.cache_creation_input_tokens,
        ),
        cache_read_input_tokens: add(a.cache_read_input_tokens, b.cache_read_input_tokens),
        reasoning_tokens: add(a.reasoning_tokens, b.reasoning_tokens),
        counters_observed: true,
    }
}

/// After an operation's `TurnComplete` its stream may stay open for at most
/// this ABSOLUTE time (one deadline, not one wait per poll) before it is
/// abandoned; usage still arriving is drained inside it. An HTTP stream can wait
/// for EOF long after the provider is done, and the receipt must not wait with it.
#[cfg(not(test))]
pub(crate) const TERMINAL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
pub(crate) const TERMINAL_GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// Body-free text of a child receipt that could not be settled.
const RECEIPT_FAILED: &str =
    "Provider failover stopped: this attempt's usage receipt could not be settled.";

/// One delegated child's pinned targets, cursor and accounting context
/// (Story 23.6 AC4/AC7/AC8). The child runner owns it for the child's life: a
/// switch stays selected for the rest of that child and is never shared with the
/// parent turn or a sibling.
pub struct ChildRouting {
    plan: FailoverPlan,
    cursor: usize,
    /// Set by the runner once the child has delivered any fragment: no switch
    /// follows it.
    pub latched: bool,
    /// Set around the open of a request that carries an operator instruction: that text is
    /// only ever offered to the provider the operator saw (the current target), never to a
    /// replacement after a failed open.
    #[cfg(feature = "local-engage")]
    pub pin_current_target: bool,
    /// Tried immediately before the concrete provider is first called, AFTER window and
    /// allowance admission; `false` means the dispatch was revoked and nothing is sent. It
    /// is the proof of dispatch of an operator instruction: a refusal before this point
    /// offered the text to no provider.
    #[cfg(feature = "local-engage")]
    pub dispatch_gate: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    subject: String,
    session_id: String,
    ledger: Option<Arc<dyn UsageLedgerPort>>,
    tier: ModelTier,
    parent_ctx: u32,
    /// Receipt writes started by dropped attempts; joined before the next admission.
    pending: Arc<parking_lot::Mutex<Vec<tokio::task::JoinHandle<Result<(), String>>>>>,
    /// Whether every target was validated for the tools this child offers
    /// (the plan is built from the child's effective, filtered tool set).
    tools_proven: bool,
    /// Local trace capture: the recorder and the owning trace every admitted
    /// attempt's span joins (Story 23.8 AC2).
    trace: Option<(TraceRecorder, String)>,
    /// Story 23.7 (AC5/AC6): the child attempt these operations belong to, its
    /// allowance (when one is configured) and the admitted-operation counter.
    child: Option<String>,
    budget: Option<Arc<ChildSpend>>,
    /// Story 28.6: the room this child's work is metered against, inherited with its cause
    /// from the work that spawned it. `None`: not in a room.
    room: Option<super::room_dispatch::RoomScope>,
    operations: u32,
}

impl ChildRouting {
    pub fn new(
        targets: Vec<PlannedTarget>,
        route: &ChildRoute,
        ledger: Option<Arc<dyn UsageLedgerPort>>,
        tier: ModelTier,
        parent_ctx: u32,
        tools_proven: bool,
    ) -> Self {
        Self {
            tools_proven,
            trace: None,
            plan: FailoverPlan { targets },
            cursor: 0,
            latched: false,
            #[cfg(feature = "local-engage")]
            pin_current_target: false,
            #[cfg(feature = "local-engage")]
            dispatch_gate: None,
            child: None,
            budget: None,
            room: None,
            operations: 0,
            subject: format!("subagent '{}'", route.role),
            session_id: route.session_id.clone(),
            ledger,
            tier,
            parent_ctx,
            pending: Arc::default(),
        }
    }

    /// Attribute every admitted operation's receipt to this child attempt and,
    /// when an allowance is configured, reserve each operation against it
    /// before the request is sent.
    pub fn with_child(mut self, child: &str, budget: Option<Arc<ChildSpend>>) -> Self {
        self.child = Some(child.to_owned());
        self.subject = format!("{} attempt {child}", self.subject);
        self.budget = budget;
        self
    }

    /// Meter every operation of this child against the room of the work that spawned it: its
    /// session, and the cause the spawning work had. The room's account is the child's too.
    pub fn with_room(mut self, room: Option<super::room_dispatch::RoomScope>) -> Self {
        self.room = room;
        self
    }

    /// Record one span per admitted attempt into the parent turn's trace
    /// (`parent_trace_id`, 32 lower-case hex). Without a valid parent trace the
    /// child's attempts share one fresh trace instead of being lost.
    pub fn with_trace(mut self, recorder: TraceRecorder, parent_trace_id: Option<&str>) -> Self {
        let owning = parent_trace_id
            .filter(|id| is_trace_id(id))
            .map(str::to_owned)
            .or_else(random_trace_id);
        self.trace = owning.map(|id| (recorder, id));
        self
    }

    /// Await every receipt write an earlier attempt's drop started, so one receipt
    /// per admitted operation is durable before the next admission or publish.
    /// A receipt that could not be appended is an error: no replacement is
    /// admitted and the child does not complete on an unsettled operation.
    pub async fn join_receipts(&self) -> Result<(), String> {
        let handles: Vec<_> = self.pending.lock().drain(..).collect();
        let mut failure = Ok(());
        for handle in handles {
            let settled = handle
                .await
                .unwrap_or_else(|_| Err(RECEIPT_FAILED.to_owned()));
            if failure.is_ok() {
                failure = settled;
            }
        }
        failure
    }

    /// Open one provider stream for this child on the selected target, advancing
    /// along the route after a settled failed open that the matrix allows. The
    /// `Err` is a body-free text for the child's operator; every admitted attempt
    /// has its own receipt, and a refused one has none.
    pub async fn open(
        &mut self,
        messages: &[Message],
        options: &mut CompletionOptions,
        events: &EventBus,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(BoxStream<'static, StreamChunk>, AttemptReceipt), String> {
        // The switch notice is held until the replacement is admitted.
        let mut switch_notice: Option<String> = None;
        loop {
            // Cancellation wins before any admission, including a replacement.
            self.join_receipts().await?;
            if cancel.is_cancelled() {
                return Err(
                    "Provider failover stopped: the child was cancelled before the next admission."
                        .to_owned(),
                );
            }
            let planned = &self.plan.targets[self.cursor];
            if self.cursor > 0 {
                options.model.clone_from(&planned.target.model);
                // The effort was resolved for the primary model: a replacement
                // gets its provider default, never another model's tier.
                options.reasoning = crate::domain::models::Reasoning::ModelDefault;
            }
            // A routed child needs a proven window for its destination, primary included.
            let Some(window) = planned.context_window else {
                return Err(self.stop(
                    events,
                    &StopCause::Refused("its context window cannot be established"),
                ));
            };
            if estimated_request_tokens(messages, options) + options.max_tokens as usize
                > window as usize
            {
                return Err(self.stop(
                    events,
                    &StopCause::Refused("the request does not fit its context window"),
                ));
            }
            if !options.tools.is_empty() && !self.tools_proven {
                return Err(self.stop(
                    events,
                    &StopCause::Refused("its tool use was not validated for this request"),
                ));
            }
            // The room's account first (Story 28.6): a request the room refuses reserves
            // nothing on the child, and one the child refuses gives the room back its share.
            let room_grant = match &self.room {
                Some(scope) => {
                    let admitted = scope
                        .dispatch
                        .admit(
                            &scope.work,
                            &super::room_dispatch::serving_id(planned.provider.as_ref()),
                            &options.model,
                            (estimated_request_tokens(messages, options) as u64).saturating_mul(3),
                            u64::from(options.max_tokens),
                        )
                        .await;
                    match admitted {
                        Ok(grant) => grant,
                        Err(stop) => {
                            return Err(self.stop(events, &StopCause::Refused(stop.words())));
                        }
                    }
                }
                None => None,
            };
            // The host's daily spend cap holds the same worst case until this attempt's row is
            // in the ledger (Story 26.11). A request it refuses reserves nothing on the child.
            let ordinal = self.operations.saturating_add(1);
            let daily_grant = match self.budget.as_ref().and_then(|budget| budget.daily()) {
                // Boxed: this future is awaited deep inside the child's already large one.
                Some(daily) => match Box::pin(daily.admit(
                    Box::new(self.proto_entry(planned, &options.model, ordinal)),
                    (estimated_request_tokens(messages, options) as u64).saturating_mul(3),
                    u64::from(options.max_tokens),
                ))
                .await
                {
                    Ok(grant) => grant,
                    Err(stop) => {
                        if let Some(grant) = room_grant {
                            grant.release();
                        }
                        return Err(self.stop(events, &StopCause::Refused(stop.words())));
                    }
                },
                None => None,
            };
            // The reservation covers the worst case of THIS request on the route
            // that will serve it; a request that does not fit is never sent.
            let reservation = match &self.budget {
                Some(budget) => match budget.reserve(
                    &planned.provider.provider_id(),
                    &options.model,
                    (estimated_request_tokens(messages, options) as u64).saturating_mul(3),
                    u64::from(options.max_tokens),
                ) {
                    Ok(reservation) => Some(reservation),
                    Err(stop) => {
                        if let Some(grant) = room_grant {
                            grant.release();
                        }
                        if let Some(grant) = daily_grant {
                            grant.release();
                        }
                        return Err(
                            self.stop(events, &StopCause::Allowance(stop.dimension, stop.limit))
                        );
                    }
                },
                None => None,
            };
            // The last decision before the request goes anywhere: revoked, it is not an
            // admitted operation. Nothing was sent, so every account gives its share back and
            // no receipt is made or counted.
            #[cfg(feature = "local-engage")]
            if let Some(gate) = &self.dispatch_gate
                && !gate()
            {
                if let Some(grant) = room_grant {
                    grant.release();
                }
                if let Some(grant) = daily_grant {
                    grant.release();
                }
                if let Some(reservation) = reservation {
                    reservation.release();
                }
                return Err(self.stop(
                    events,
                    &StopCause::Refused("the operator instruction was revoked before dispatch"),
                ));
            }
            if let Some(text) = switch_notice.take() {
                self.notify(events, NoticeLevel::Advisory, text);
            }
            self.operations = ordinal;
            let mut receipt = self.receipt(planned, &options.model);
            receipt.reservation = reservation;
            receipt.room = room_grant;
            receipt.daily = daily_grant;
            match planned
                .provider
                .stream_completion(messages.to_vec(), options.clone())
                .await
            {
                Ok(stream) => return Ok((stream, receipt)),
                Err(error) => {
                    // The failed open is an admitted operation: it settles one row
                    // whose usage is unknown, never zero and never the winner's.
                    receipt.fail_open();
                    receipt.settle().await?;
                    #[cfg(feature = "local-engage")]
                    if self.pin_current_target {
                        return Err(self.stop(
                            events,
                            &StopCause::Refused(
                                "an operator instruction is never sent to a replacement provider",
                            ),
                        ));
                    }
                    match self
                        .plan
                        .next(self.cursor, &error, self.latched, messages, options)
                    {
                        Next::Switch(reason) => {
                            let from = &self.plan.targets[self.cursor].target;
                            let to = &self.plan.targets[self.cursor + 1].target;
                            switch_notice =
                                Some(render_switch(Some(&self.subject), from, to, reason));
                            self.cursor += 1;
                        }
                        Next::Stop(cause) => return Err(self.stop(events, &cause)),
                    }
                }
            }
        }
    }

    fn stop(&self, events: &EventBus, cause: &StopCause) -> String {
        let text = render_stop(
            Some(&self.subject),
            &self.plan.targets[self.cursor].target,
            self.cursor + 1,
            cause,
        );
        // A child's failure must not abort the parent turn: advisory, not error.
        self.notify(events, NoticeLevel::Advisory, text.clone());
        text
    }

    fn notify(&self, events: &EventBus, level: NoticeLevel, message: String) {
        let _ = events.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(self.session_id.clone()),
            level,
            message,
        });
    }

    /// The row an attempt of this child would write, before it has any usage: the shape the
    /// daily cap makes its durable hold from.
    fn proto_entry(&self, planned: &PlannedTarget, model: &str, ordinal: u32) -> UsageLedgerEntry {
        let mut receipt = self.receipt(planned, model);
        receipt.ledger = None;
        receipt.span = None;
        receipt.child = self.child.as_ref().map(|child_id| ChildAttribution {
            child_id: child_id.clone(),
            operation: ordinal,
        });
        receipt.entry()
    }

    fn receipt(&self, planned: &PlannedTarget, model: &str) -> AttemptReceipt {
        AttemptReceipt {
            ledger: self.ledger.clone(),
            session_id: self.session_id.clone(),
            provider_id: planned.provider.provider_id(),
            model: model.to_owned(),
            tier: self.tier,
            parent_ctx: self.parent_ctx,
            usage: None,
            prior: None,
            unproved: false,
            terminal: false,
            pending: self.pending.clone(),
            reservation: None,
            room: None,
            daily: None,
            child: self.child.as_ref().map(|child_id| ChildAttribution {
                child_id: child_id.clone(),
                operation: self.operations,
            }),
            span: self.trace.as_ref().and_then(|(recorder, trace_id)| {
                AttemptSpan::start(recorder.clone(), trace_id.clone(), &self.session_id)
            }),
        }
    }
}

fn is_trace_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && id.bytes().any(|byte| byte != b'0')
}

fn random_hex<const N: usize>() -> Option<String> {
    use rand_core::{OsRng, RngCore};
    let mut bytes = [0u8; N];
    OsRng.try_fill_bytes(&mut bytes).ok()?;
    bytes.iter().any(|byte| *byte != 0).then(|| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    })
}

fn random_trace_id() -> Option<String> {
    random_hex::<16>()
}

/// The measured span of one admitted child attempt. Started when the receipt is
/// created (immediately before the provider call), frozen at the first
/// resolution (terminal chunk, error, interruption, failed open or drop) and
/// appended only after that attempt's receipt row has been written.
struct AttemptSpan {
    recorder: TraceRecorder,
    session_id: String,
    trace_id: String,
    span_id: String,
    start_unix_nano: u64,
    started: std::time::Instant,
    frozen: Option<(u64, OperationOutcome)>,
}

impl AttemptSpan {
    fn start(recorder: TraceRecorder, trace_id: String, session_id: &str) -> Option<Self> {
        let span_id = random_hex::<8>()?;
        let start_unix_nano = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos(),
        )
        .ok()
        .filter(|nanos| *nanos > 0)?;
        Some(Self {
            recorder,
            session_id: session_id.to_owned(),
            trace_id,
            span_id,
            start_unix_nano,
            started: std::time::Instant::now(),
            frozen: None,
        })
    }

    /// The first outcome wins.
    fn freeze(&mut self, outcome: OperationOutcome) {
        if self.frozen.is_none() {
            let elapsed = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.frozen = Some((self.start_unix_nano.saturating_add(elapsed), outcome));
        }
    }

    fn record(mut self) {
        self.freeze(OperationOutcome::Aborted);
        let (end, outcome) = self.frozen.expect("frozen above");
        let span = ProviderSpan::new(
            self.trace_id,
            self.span_id,
            self.start_unix_nano,
            end,
            outcome,
        );
        if span.validate().is_ok() {
            self.recorder.record(&self.session_id, span);
        } else {
            warn_recording_failed_once();
        }
    }
}

/// The usage receipt of one admitted child attempt: the actual provider and
/// model that served it and what it measured, or unknown provenance. It is
/// written exactly once — by [`AttemptReceipt::settle`] for a failed open, or
/// when the attempt's stream is dropped (every exit of the child's loop).
pub struct AttemptReceipt {
    ledger: Option<Arc<dyn UsageLedgerPort>>,
    session_id: String,
    provider_id: String,
    model: String,
    tier: ModelTier,
    parent_ctx: u32,
    usage: Option<UsageInfo>,
    /// Proved usage of abandoned internal retries of this operation (M12).
    prior: Option<UsageInfo>,
    /// An abandoned internal retry spent usage this receipt cannot attribute.
    unproved: bool,
    /// The provider's own terminal record arrived and no error voided it. A cumulative usage
    /// snapshot before that is not the operation's final usage: only this makes counters proof.
    terminal: bool,
    pending: Arc<parking_lot::Mutex<Vec<tokio::task::JoinHandle<Result<(), String>>>>>,
    /// Story 23.7: the operation's reserved worst case; settled with the row.
    reservation: Option<Reservation>,
    /// Story 28.6: the same operation's share of the room's account, settled with the row.
    room: Option<super::room_dispatch::RoomGrant>,
    /// Story 26.11: the same operation's hold on the daily spend cap, kept until its row is
    /// in the ledger. An attempt of unknown usage is written with the hold's worst case.
    daily: Option<DailyGrant>,
    child: Option<ChildAttribution>,
    span: Option<AttemptSpan>,
}

impl AttemptReceipt {
    fn freeze_span(&mut self, outcome: OperationOutcome) {
        if let Some(span) = self.span.as_mut() {
            span.freeze(outcome);
        }
    }

    /// The open itself failed: the attempt's span ends as a provider error.
    fn fail_open(&mut self) {
        self.freeze_span(OperationOutcome::ProviderError);
    }

    /// The child interrupted the attempt (cancellation or kill).
    pub fn interrupted(&mut self) {
        self.freeze_span(OperationOutcome::Cancelled);
    }

    /// The stream outlived its terminal grace and was abandoned: usage that
    /// might still have followed is unproved, so the row is Unknown provenance.
    pub fn abandoned(&mut self) {
        self.unproved = true;
    }

    /// The stream ended without a terminal event.
    pub fn incomplete(&mut self) {
        self.freeze_span(OperationOutcome::Incomplete);
    }

    pub fn observe(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal,
            } => {
                if stop_reason.clone().when_explicit(*explicit_terminal)
                    != crate::domain::models::StopReason::Cancelled
                {
                    self.terminal = true;
                }
                self.freeze_span(
                    if stop_reason.clone().when_explicit(*explicit_terminal)
                        == crate::domain::models::StopReason::Cancelled
                    {
                        OperationOutcome::Cancelled
                    } else {
                        OperationOutcome::Ok
                    },
                );
            }
            StreamChunk::Error { .. } => {
                // An error after a terminal voids it: the tail of the response is unknown.
                self.terminal = false;
                self.unproved = true;
                self.freeze_span(OperationOutcome::ProviderError);
            }
            _ => {}
        }
        match chunk {
            StreamChunk::Usage { usage, .. } => self.usage = Some(usage.clone()),
            StreamChunk::AccountingUsage { usage } if usage.counters_observed => {
                self.usage = Some(usage.clone());
            }
            StreamChunk::AccountingRetry { usage } => match usage {
                Some(previous) if previous.counters_observed => {
                    self.prior = Some(match self.prior.take() {
                        None => previous.clone(),
                        Some(total) => add_usage(&total, previous),
                    });
                    // The current attempt's counters restart after a retry.
                    self.usage = None;
                }
                _ => self.unproved = true,
            },
            _ => {}
        }
    }

    fn total_usage(&self) -> Option<UsageInfo> {
        match (&self.prior, &self.usage) {
            (Some(prior), Some(current)) => Some(add_usage(prior, current)),
            (Some(prior), None) => Some(prior.clone()),
            (None, current) => current.clone(),
        }
    }

    fn entry(&self) -> UsageLedgerEntry {
        let observed = !self.unproved
            && self.terminal
            && self
                .usage
                .as_ref()
                .is_some_and(|usage| usage.counters_observed);
        UsageLedgerEntry {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            session_id: self.session_id.clone(),
            conversation_id: self.session_id.clone(),
            provider_id: self.provider_id.clone(),
            model: self.model.clone(),
            tier: self.tier,
            step_kind: None,
            escalation_reason: EscalationReason::None,
            usage: match self.total_usage() {
                Some(usage) => TokenUsage::from_usage(&usage, self.parent_ctx),
                None => TokenUsage {
                    tokens_in: 0,
                    tokens_out: 0,
                    parent_ctx: self.parent_ctx,
                    cache_creation_tokens: None,
                    cache_read_tokens: None,
                    reasoning_tokens: None,
                },
            },
            provenance: Some(if observed {
                UsageProvenance::Observed
            } else {
                UsageProvenance::Unknown
            }),
            child: self.child.clone(),
        }
    }

    /// Hand the receipt's single append to ONE owned, tracked task and disarm
    /// the drop write. The task is the only writer: once it has started, a
    /// cancelled caller (or this receipt's drop) can neither lose the row nor
    /// write it a second time, and `join_receipts` still awaits it.
    fn start_write(&mut self) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        // An attempt not resolved by now is measured as aborted at this moment.
        let span = self.span.take().map(|mut span| {
            span.freeze(OperationOutcome::Aborted);
            span
        });
        let mut entry = self.entry();
        if let Some(grant) = &self.daily {
            // The row is the hold's attempt, and says so: it carries the hold's identity.
            grant.stamp(&mut entry);
            if entry.provenance != Some(UsageProvenance::Observed) {
                // Unknown usage is never free: under the daily cap the row carries the worst case.
                entry.usage = TokenUsage {
                    parent_ctx: self.parent_ctx,
                    ..grant.worst_case_usage().clone()
                };
            }
        }
        // The allowance is settled with the row: measured counters when proved,
        // else the whole reservation (unknown usage is never free).
        let measured =
            (entry.provenance == Some(UsageProvenance::Observed)).then_some(&entry.usage);
        if let Some(mut reservation) = self.reservation.take() {
            reservation.settle(measured);
        }
        if let Some(grant) = self.room.take() {
            grant.settle(measured);
        }
        let daily = self.daily.take();
        let Some(ledger) = self.ledger.take() else {
            if let Some(span) = span {
                span.record();
            }
            return None;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            if let Some(span) = span {
                span.record();
            }
            return None;
        };
        let (done, written) = tokio::sync::oneshot::channel();
        // The span follows its receipt row, never the other way round.
        let handle = runtime.spawn(async move {
            let append = async {
                ledger.append(entry).await.map_err(|error| {
                    tracing::warn!("child usage receipt could not be appended: {error}");
                    RECEIPT_FAILED.to_owned()
                })
            };
            // The daily hold is given back only by the row that replaces it.
            let result = match daily {
                Some(grant) => grant.settle(append).await,
                None => append.await,
            };
            if let Some(span) = span {
                span.record();
            }
            let _ = done.send(result.clone());
            result
        });
        self.pending.lock().push(handle);
        Some(written)
    }

    /// Write the row now. Cancelling this future leaves the owned write task
    /// running and tracked; it is never started twice.
    pub async fn settle(&mut self) -> Result<(), String> {
        match self.start_write() {
            Some(written) => written
                .await
                .unwrap_or_else(|_| Err(RECEIPT_FAILED.to_owned())),
            None => Ok(()),
        }
    }
}

impl Drop for AttemptReceipt {
    fn drop(&mut self) {
        let _ = self.start_write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::failover::FailoverRouteConfig;
    use crate::domain::models::provider::ModelDescriptor;
    use crate::domain::models::{MessageRole, StreamChunk};
    use crate::domain::ports::ProbeOutcome;
    use async_trait::async_trait;
    use futures::stream::BoxStream;

    /// A provider that lists fixed models and answers `delegate` from a table.
    struct Catalogue {
        id: String,
        models: Vec<(String, u32, bool)>,
        delegates: Vec<Arc<dyn StreamingProvider>>,
        stale: bool,
        default_window: Option<u32>,
    }

    #[async_trait]
    impl StreamingProvider for Catalogue {
        async fn stream_completion(
            &self,
            _messages: Vec<Message>,
            _options: CompletionOptions,
        ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
            Err(ProviderError::Other("the catalogue never streams".into()))
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            self.id.clone()
        }
        fn delegate(&self, provider_id: Option<&str>) -> Option<Arc<dyn StreamingProvider>> {
            match provider_id {
                None => self.delegates.first().cloned(),
                Some(id) => self
                    .delegates
                    .iter()
                    .find(|delegate| delegate.provider_id() == id)
                    .cloned(),
            }
        }
        fn default_context_window(&self, _model: &str) -> Option<u32> {
            self.default_window
        }
        fn list_models(&self) -> Vec<ModelDescriptor> {
            self.models
                .iter()
                .map(|(model, window, tools)| ModelDescriptor {
                    model_id: model.clone(),
                    display_name: model.clone(),
                    provider_id: self.id.clone(),
                    context_window: *window,
                    capabilities: tools
                        .then_some(ModelCapability::ToolUse)
                        .into_iter()
                        .collect(),
                    pricing_tier: None,
                    stale: self.stale,
                    wire_model_id: None,
                    reasoning: None,
                })
                .collect()
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: std::time::Duration::ZERO,
            })
        }
    }

    fn entry(id: &str, models: &[(&str, u32, bool)], stale: bool) -> Arc<dyn StreamingProvider> {
        Arc::new(Catalogue {
            id: id.into(),
            models: models
                .iter()
                .map(|(model, window, tools)| ((*model).to_owned(), *window, *tools))
                .collect(),
            delegates: Vec::new(),
            stale,
            default_window: None,
        })
    }

    fn router(entries: Vec<Arc<dyn StreamingProvider>>) -> Catalogue {
        Catalogue {
            id: "router".into(),
            models: Vec::new(),
            delegates: entries,
            stale: false,
            default_window: None,
        }
    }

    fn config(alternatives: Vec<ModelTarget>) -> FailoverConfig {
        FailoverConfig {
            roles: Default::default(),
            routes: vec![FailoverRouteConfig {
                provider: "a".into(),
                model: "big".into(),
                alternatives,
            }],
        }
    }

    fn options(tools: bool) -> CompletionOptions {
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "big".into(),
            max_tokens: 10,
            system_prompt: "s".into(),
            temperature: None,
            tools: if tools {
                vec![crate::domain::models::ToolDefinition {
                    name: "t".into(),
                    description: "d".into(),
                    input_schema: serde_json::json!({}),
                    parallel_safe: true,
                }]
            } else {
                Vec::new()
            },
        }
    }

    fn message(len: usize) -> Message {
        Message {
            role: MessageRole::User,
            content: "x".repeat(len),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }
    }

    fn catalogue() -> Catalogue {
        router(vec![
            entry("a", &[("big", 1000, true), ("mid", 400, true)], false),
            entry("b", &[("big-b", 200, true)], false),
        ])
    }

    #[test]
    fn only_a_route_keyed_by_the_active_pair_applies() {
        let config = config(vec![ModelTarget::new("b", "big-b")]);
        let router = catalogue();
        assert!(matches!(
            TurnRoute::resolve(&config, &router, "mid", false),
            TurnRoute::Single
        ));
        assert!(matches!(
            TurnRoute::resolve(&FailoverConfig::default(), &router, "big", false),
            TurnRoute::Single
        ));
        let TurnRoute::Failover(plan) = TurnRoute::resolve(&config, &router, "big", false) else {
            panic!("the keyed route applies");
        };
        let order: Vec<String> = plan
            .targets()
            .iter()
            .map(|planned| planned.target.to_string())
            .collect();
        assert_eq!(order, ["a/big", "b/big-b"]);
        assert_eq!(plan.min_window(), Some(200));
    }

    #[test]
    fn a_missing_destination_or_capability_refuses_before_any_request() {
        let known = catalogue();
        let missing = config(vec![ModelTarget::new("ghost", "m")]);
        let TurnRoute::Refused(text) = TurnRoute::resolve(&missing, &known, "big", false) else {
            panic!("an unbuilt provider entry is a refusal");
        };
        assert!(text.contains("ghost"), "{text}");

        let no_tools = router_with_toolless_alternative();
        let alt = config(vec![ModelTarget::new("b", "plain")]);
        assert!(matches!(
            TurnRoute::resolve(&alt, &no_tools, "big", true),
            TurnRoute::Refused(_)
        ));
        assert!(matches!(
            TurnRoute::resolve(&alt, &no_tools, "big", false),
            TurnRoute::Failover(_)
        ));

        let stale = router(vec![
            entry("a", &[("big", 1000, true)], false),
            entry("b", &[("big-b", 200, true)], true),
        ]);
        let alt = config(vec![ModelTarget::new("b", "big-b")]);
        assert!(matches!(
            TurnRoute::resolve(&alt, &stale, "big", false),
            TurnRoute::Refused(_)
        ));
    }

    #[test]
    fn an_unlisted_model_window_is_refused_only_under_a_money_cap() {
        let b: Arc<dyn StreamingProvider> = Arc::new(Catalogue {
            id: "b".into(),
            models: vec![("other".into(), 500, true)],
            delegates: Vec::new(),
            stale: false,
            default_window: Some(8_000),
        });
        let router = router(vec![entry("a", &[("big", 1000, true)], false), b]);
        let alt = config(vec![ModelTarget::new("b", "unlisted")]);
        let window = |capped| match TurnRoute::resolve_capped(&alt, &router, "big", false, capped) {
            TurnRoute::Failover(plan) => plan.targets()[1].context_window,
            _ => panic!("route applies"),
        };
        assert_eq!(window(false), Some(8_000), "accepted without a cap");
        assert_eq!(
            window(true),
            None,
            "unproven under a cap: the switch is refused"
        );
    }

    #[test]
    fn an_alternative_without_a_descriptor_is_not_proven_for_tool_use() {
        let router = router(vec![
            entry("a", &[("big", 1000, true)], false),
            entry("b", &[("other", 500, true)], false),
        ]);
        let alt = config(vec![ModelTarget::new("b", "unlisted")]);
        assert!(matches!(
            TurnRoute::resolve(&alt, &router, "big", true),
            TurnRoute::Refused(_)
        ));
        assert!(matches!(
            TurnRoute::resolve(&alt, &router, "big", false),
            TurnRoute::Failover(_)
        ));
    }

    fn router_with_toolless_alternative() -> Catalogue {
        router(vec![
            entry("a", &[("big", 1000, true)], false),
            entry("b", &[("plain", 500, false)], false),
        ])
    }

    #[test]
    fn the_next_candidate_must_have_a_known_window_that_holds_the_request() {
        let router = catalogue();
        let config = config(vec![
            ModelTarget::new("b", "big-b"),
            ModelTarget::new("a", "unlisted"),
        ]);
        let TurnRoute::Failover(plan) = TurnRoute::resolve(&config, &router, "big", false) else {
            panic!("route applies");
        };
        let transient = ProviderError::ConnectFailed("x".into());
        let small = [message(100)];
        assert_eq!(
            plan.next(0, &transient, false, &small, &options(false)),
            Next::Switch(SwitchReason::ConnectFailure)
        );
        let large = [message(2_000)];
        assert_eq!(
            plan.next(0, &transient, false, &large, &options(false)),
            Next::Stop(StopCause::Refused(
                "the request does not fit its context window"
            ))
        );
        assert_eq!(
            plan.next(1, &transient, false, &small, &options(false)),
            Next::Stop(StopCause::Refused(
                "its context window cannot be established"
            ))
        );
        assert_eq!(
            plan.next(2, &transient, false, &small, &options(false)),
            Next::Stop(StopCause::Exhausted(SwitchReason::ConnectFailure))
        );
        assert_eq!(
            plan.next(0, &transient, true, &small, &options(false)),
            Next::Stop(StopCause::NoReplay(SwitchReason::ConnectFailure))
        );
    }

    #[test]
    fn the_estimate_counts_replay_items_and_errs_high() {
        let mut with_replay = message(10);
        with_replay.provider_replay = vec![crate::domain::models::ProviderReplayItem {
            provider: "p".into(),
            model: "m".into(),
            payload: Arc::new(serde_json::json!({ "blob": "x".repeat(3_000) })),
            scope: None,
        }];
        let plain = estimated_request_tokens(&[message(10)], &options(false));
        let replayed = estimated_request_tokens(&[with_replay], &options(false));
        assert!(replayed >= plain + 1_000, "{plain} vs {replayed}");
        // Three bytes per token, not four.
        assert!(estimated_request_tokens(&[message(300)], &options(false)) >= 100);
    }

    #[test]
    fn the_estimate_counts_messages_prompt_and_tools() {
        let none = estimated_request_tokens(&[], &options(false));
        let with_tools = estimated_request_tokens(&[], &options(true));
        assert!(with_tools > none);
        assert!(
            estimated_request_tokens(&[message(400)], &options(false)) >= none + 100,
            "400 characters are about 100 tokens"
        );
    }
}

/// Story 23.6 — the failure matrix, order, no-replay and accounting witnessed
/// through the production turn loop (`run_turn_recorded`) over scripted
/// providers; no network, no sleeps.
#[cfg(test)]
mod turn_tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::domain::errors::StorageError;
    use crate::domain::models::provider::ModelDescriptor;
    use crate::domain::models::{MessageRole, StopReason, ToolDefinition, TurnOrigin};
    use crate::domain::ports::{LedgerReadMode, ProbeOutcome};
    use crate::domain::services::model_router::ResolvedModel;
    use crate::domain::services::tool_scheduler::ToolScheduler;
    use crate::infrastructure::runtime::turn::run_turn_recorded;

    type Open = Result<Vec<StreamChunk>, fn() -> ProviderError>;

    struct Script {
        id: &'static str,
        opens: Mutex<VecDeque<Open>>,
        requests: AtomicUsize,
        models: Mutex<Vec<String>>,
        reasonings: Mutex<Vec<crate::domain::models::Reasoning>>,
        saw_no_resend: std::sync::atomic::AtomicBool,
        cancel_on_open: Option<CancellationToken>,
    }

    impl Script {
        fn new(id: &'static str, opens: Vec<Open>) -> Arc<Self> {
            Arc::new(Self {
                id,
                opens: Mutex::new(opens.into()),
                requests: AtomicUsize::new(0),
                models: Mutex::new(Vec::new()),
                reasonings: Mutex::new(Vec::new()),
                saw_no_resend: std::sync::atomic::AtomicBool::new(false),
                cancel_on_open: None,
            })
        }
        /// A script whose every open cancels `token` (the operator interrupts mid-attempt).
        fn cancelling(id: &'static str, opens: Vec<Open>, token: CancellationToken) -> Arc<Self> {
            Arc::new(Self {
                id,
                opens: Mutex::new(opens.into()),
                requests: AtomicUsize::new(0),
                models: Mutex::new(Vec::new()),
                reasonings: Mutex::new(Vec::new()),
                saw_no_resend: std::sync::atomic::AtomicBool::new(false),
                cancel_on_open: Some(token),
            })
        }
        fn count(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl StreamingProvider for Script {
        async fn stream_completion(
            &self,
            _messages: Vec<Message>,
            options: CompletionOptions,
        ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = &self.cancel_on_open {
                token.cancel();
            }
            self.saw_no_resend.store(
                crate::adapters::provider::ambiguous_resend_forbidden(),
                Ordering::SeqCst,
            );
            self.reasonings.lock().await.push(options.reasoning);
            self.models.lock().await.push(options.model);
            match self.opens.lock().await.pop_front() {
                Some(Ok(chunks)) => Ok(Box::pin(futures::stream::iter(chunks))),
                Some(Err(error)) => Err(error()),
                None => Err(ProviderError::Other("script exhausted".into())),
            }
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            self.id.into()
        }
        fn list_models(&self) -> Vec<ModelDescriptor> {
            Vec::new()
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: std::time::Duration::ZERO,
            })
        }
    }

    #[derive(Default)]
    struct Rows(Mutex<Vec<(String, String, Option<UsageProvenance>)>>, bool);

    #[async_trait]
    impl UsageLedgerPort for Rows {
        async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
            self.0
                .lock()
                .await
                .push((entry.provider_id, entry.model, entry.provenance));
            if self.1 {
                return Err(StorageError::Other("disk full".into()));
            }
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

    /// Allows everything without asking, so a scripted tool call never waits.
    struct Yolo;

    impl crate::domain::ports::SecurityPort for Yolo {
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

    /// A `Read` tool that always succeeds.
    struct ReadTool;

    #[async_trait]
    impl crate::domain::ports::ToolSetPort for ReadTool {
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

    fn connect() -> ProviderError {
        ProviderError::ConnectFailed("refused".into())
    }
    fn auth() -> ProviderError {
        ProviderError::AuthenticationFailed
    }

    fn answer() -> Open {
        Ok(vec![
            StreamChunk::Text {
                content: "hello".into(),
                parent_tool_use_id: None,
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            },
        ])
    }

    fn plan(targets: &[(&str, &str, Arc<Script>)]) -> TurnRoute {
        TurnRoute::Failover(FailoverPlan::new(
            targets
                .iter()
                .map(|(provider, model, script)| PlannedTarget {
                    target: ModelTarget::new(*provider, *model),
                    provider: script.clone(),
                    context_window: Some(100_000),
                })
                .collect(),
        ))
    }

    /// Events as short labels, and the ledger rows, of one turn.
    async fn run(
        route: TurnRoute,
        tools: Vec<ToolDefinition>,
        tool_set: Arc<dyn crate::domain::ports::ToolSetPort>,
    ) -> (Vec<String>, Vec<(String, String, Option<UsageProvenance>)>) {
        run_ledger(route, tools, tool_set, false).await
    }

    async fn run_ledger(
        route: TurnRoute,
        tools: Vec<ToolDefinition>,
        tool_set: Arc<dyn crate::domain::ports::ToolSetPort>,
        failing_ledger: bool,
    ) -> (Vec<String>, Vec<(String, String, Option<UsageProvenance>)>) {
        run_full(
            route,
            tools,
            tool_set,
            failing_ledger,
            CancellationToken::new(),
        )
        .await
    }

    async fn run_full(
        route: TurnRoute,
        tools: Vec<ToolDefinition>,
        tool_set: Arc<dyn crate::domain::ports::ToolSetPort>,
        failing_ledger: bool,
        cancel: CancellationToken,
    ) -> (Vec<String>, Vec<(String, String, Option<UsageProvenance>)>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let security: Arc<dyn crate::domain::ports::SecurityPort> = Arc::new(Yolo);
        let approval = crate::domain::services::approval_runtime::ApprovalRuntime::new(
            16,
            Arc::new(crate::adapters::noop::NoOpApprovalPersistence),
        );
        let scheduler = ToolScheduler::new(security.clone(), tool_set.clone(), approval, 16);
        let rows = Arc::new(Rows(Mutex::default(), failing_ledger));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_turn_recorded(
                Script::new("unused", Vec::new()),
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
                    reasoning: crate::domain::models::Reasoning::Effort(
                        crate::domain::models::Effort::High,
                    ),
                    session_id: None,
                    model: "big".into(),
                    max_tokens: 10,
                    system_prompt: String::new(),
                    temperature: None,
                    tools,
                },
                tx,
                security,
                tool_set,
                scheduler,
                "conv".into(),
                Arc::new(crate::adapters::noop::NoOpStorage),
                crate::domain::models::Conversation::default(),
                None,
                None,
                cancel,
                rows.clone(),
                ResolvedModel {
                    model: "big".into(),
                    tier: ModelTier::CheapAgentic,
                    escalation_reason: EscalationReason::None,
                },
                None,
                0,
                None,
                "sess".into(),
                TurnOrigin::Interactive,
                false,
                None,
                None,
                None,
                route,
            ),
        )
        .await
        .expect("the turn must finish, not stall");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::SystemNotice { level, message, .. } => {
                    events.push(format!("notice:{level:?}:{message}"));
                }
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::Text { .. },
                    ..
                } => events.push("text".into()),
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::Error { content },
                    ..
                } => events.push(format!("error:{content}")),
                _ => {}
            }
        }
        let rows = rows.0.lock().await.clone();
        (events, rows)
    }

    async fn simple(
        route: TurnRoute,
    ) -> (Vec<String>, Vec<(String, String, Option<UsageProvenance>)>) {
        run(
            route,
            Vec::new(),
            Arc::new(crate::adapters::noop::NoOpToolSet),
        )
        .await
    }

    #[tokio::test]
    async fn an_eligible_failure_advances_once_in_order_and_b_answers() {
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let c = Script::new("c", vec![answer()]);
        let route = plan(&[
            ("a", "big", a.clone()),
            ("b", "big-b", b.clone()),
            ("c", "m", c.clone()),
        ]);
        let (events, rows) = simple(route).await;
        assert_eq!((a.count(), b.count(), c.count()), (1, 1, 0));
        assert_eq!(*b.models.lock().await, ["big-b"]);
        // Story 22.1a: the primary's tier is not carried to another model.
        use crate::domain::models::{Effort, Reasoning};
        assert_eq!(
            *a.reasonings.lock().await,
            [Reasoning::Effort(Effort::High)]
        );
        assert_eq!(*b.reasonings.lock().await, [Reasoning::ModelDefault]);
        assert!(
            events[0].starts_with("notice:Advisory:Provider switch"),
            "{events:?}"
        );
        assert!(events[0].contains("a/big -> b/big-b"));
        assert_eq!(events.iter().filter(|e| *e == "text").count(), 1);
        let served: Vec<_> = rows.iter().map(|r| (r.0.as_str(), r.1.as_str())).collect();
        assert_eq!(
            served,
            [("a", "big"), ("b", "big-b")],
            "one row per admitted attempt"
        );
        // A connection that was never established is proved non-billable.
        assert_eq!(rows[0].2, Some(UsageProvenance::Observed));
    }

    #[tokio::test]
    async fn a_success_never_touches_the_alternatives() {
        let a = Script::new("a", vec![answer()]);
        let b = Script::new("b", vec![answer()]);
        let (events, _) = simple(plan(&[("a", "big", a.clone()), ("b", "x", b.clone())])).await;
        assert_eq!((a.count(), b.count()), (1, 0));
        assert!(events.iter().all(|e| !e.contains("Provider switch")));
    }

    #[tokio::test]
    async fn a_terminal_failure_sends_nothing_to_the_next_candidate() {
        let a = Script::new("a", vec![Err(auth)]);
        let b = Script::new("b", vec![answer()]);
        let (events, rows) = simple(plan(&[("a", "big", a.clone()), ("b", "x", b.clone())])).await;
        assert_eq!((a.count(), b.count()), (1, 0));
        assert_eq!(rows.len(), 1);
        let stop = events
            .iter()
            .filter(|e| e.contains("Provider failover stopped"))
            .count();
        assert_eq!(stop, 1, "{events:?}");
        assert!(events.iter().all(|e| e != "text"));
    }

    #[tokio::test]
    async fn exhaustion_is_one_terminal_failure_not_a_new_cycle() {
        let a = Script::new("a", vec![Err(connect), Err(connect)]);
        let b = Script::new("b", vec![Err(connect), Err(connect)]);
        let (events, rows) = simple(plan(&[("a", "big", a.clone()), ("b", "x", b.clone())])).await;
        assert_eq!((a.count(), b.count()), (1, 1));
        assert_eq!(rows.len(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.contains("Provider failover stopped"))
                .count(),
            1
        );
    }

    /// A receiving session's hook that hands out one marked block, as a wake's does, and
    /// records what became of it.
    struct BlockHook {
        block: Option<&'static str>,
        taken: AtomicUsize,
        unsent: AtomicUsize,
        settled: AtomicUsize,
    }

    impl BlockHook {
        fn new(block: Option<&'static str>) -> Arc<Self> {
            Arc::new(Self {
                block,
                taken: AtomicUsize::new(0),
                unsent: AtomicUsize::new(0),
                settled: AtomicUsize::new(0),
            })
        }
    }

    impl crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook for BlockHook {
        fn step_began(&self) {}
        fn step_ended(&self) {}
        fn take(
            &self,
            _can_prove_acceptance: bool,
        ) -> Option<crate::infrastructure::runtime::tui_turn_lifecycle::ConversationInjection>
        {
            let block = self.block?;
            let id = self.taken.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            Some(
                crate::infrastructure::runtime::tui_turn_lifecycle::ConversationInjection {
                    id,
                    block: block.to_owned(),
                    marker: "conv.1.test".to_owned(),
                    own_results: false,
                },
            )
        }
        fn confirm(&self, _id: u64) -> bool {
            true
        }
        fn staged(&self) -> bool {
            true
        }
        fn unsent(&self, _id: u64) {
            self.unsent.fetch_add(1, Ordering::SeqCst);
        }
        fn witness(&self, _id: u64, _: crate::adapters::provider::request_evidence::Witness) {}
        fn settled(&self, _id: u64, _: crate::adapters::provider::request_evidence::Witness) {
            self.settled.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn run_with_hook(
        route: TurnRoute,
        hook: Arc<BlockHook>,
    ) -> (Vec<String>, Vec<(String, String, Option<UsageProvenance>)>) {
        let hook: Arc<
            dyn crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook,
        > = hook;
        crate::infrastructure::runtime::tui_turn_lifecycle::CONVERSATION
            .scope(
                hook,
                run(
                    route,
                    Vec::new(),
                    Arc::new(crate::adapters::noop::NoOpToolSet),
                ),
            )
            .await
    }

    /// F-272c-3: a request that carried a conversation block (a wake's results, a peer's or
    /// session's message) is delivered input. If it fails, no replacement candidate is sent
    /// the block, or the turn without it: the turn stops, once, and the block's receipt is the
    /// first attempt's.
    #[tokio::test]
    async fn a_failure_after_a_block_was_attached_sends_nothing_to_the_next_candidate() {
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let hook = BlockHook::new(Some("[conversation delivery conv.1.test]\nresult"));
        let (events, rows) = run_with_hook(
            plan(&[("a", "big", a.clone()), ("b", "x", b.clone())]),
            Arc::clone(&hook),
        )
        .await;
        assert_eq!(a.count(), 1, "the block went out once");
        assert_eq!(b.count(), 0, "the second candidate gets no request at all");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.contains("Provider failover stopped"))
                .count(),
            1,
            "{events:?}"
        );
        assert!(
            events.iter().all(|e| !e.contains("Provider switch")),
            "{events:?}"
        );
        assert!(events.iter().all(|e| e != "text"));
        let stop = events
            .iter()
            .find(|e| e.contains("Provider failover stopped"))
            .expect("one stop notice");
        assert!(
            stop.contains("a message from another session or a background task attached"),
            "{stop}"
        );
        assert!(
            !stop.contains("output or a tool effect"),
            "no output happened: {stop}"
        );
        assert_eq!(hook.taken.load(Ordering::SeqCst), 1, "never taken twice");
        assert_eq!(
            hook.settled.load(Ordering::SeqCst),
            1,
            "its receipt is the first attempt's, settled once"
        );
    }

    /// The same failure with no block attached still fails over: the stop is the block's, not
    /// the route's.
    #[tokio::test]
    async fn the_same_failure_without_a_block_still_fails_over() {
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let hook = BlockHook::new(None);
        let (events, _) = run_with_hook(
            plan(&[("a", "big", a.clone()), ("b", "x", b.clone())]),
            hook,
        )
        .await;
        assert_eq!((a.count(), b.count()), (1, 1));
        assert!(events.iter().any(|e| e.contains("Provider switch")));
        assert_eq!(events.iter().filter(|e| *e == "text").count(), 1);
    }

    #[tokio::test]
    async fn a_stream_that_breaks_after_output_is_not_replayed() {
        let a = Script::new(
            "a",
            vec![Ok(vec![StreamChunk::Text {
                content: "partial".into(),
                parent_tool_use_id: None,
            }])],
        );
        let b = Script::new("b", vec![answer()]);
        let (_, rows) = simple(plan(&[("a", "big", a.clone()), ("b", "x", b.clone())])).await;
        assert_eq!((a.count(), b.count()), (1, 0));
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn a_failed_continuation_after_a_tool_call_does_not_replay_the_turn() {
        let tool_call: Open = Ok(vec![
            StreamChunk::ToolUse {
                id: "t1".into(),
                name: "Read".into(),
                input: serde_json::json!({}),
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::ToolUse,
                explicit_terminal: true,
            },
        ]);
        let a = Script::new("a", vec![tool_call, Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let (events, _) = run(
            plan(&[("a", "big", a.clone()), ("b", "x", b.clone())]),
            Vec::new(),
            Arc::new(ReadTool),
        )
        .await;
        assert_eq!((a.count(), b.count()), (2, 0), "{events:?}");
        assert!(
            events
                .iter()
                .any(|e| e.contains("no other candidate received it"))
        );
    }

    #[tokio::test]
    async fn a_failed_receipt_append_stops_the_replacement_on_a_non_ask_surface() {
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let route = plan(&[("a", "big", a.clone()), ("b", "x", b.clone())]);
        let (events, _) = run_ledger(
            route,
            Vec::new(),
            Arc::new(crate::adapters::noop::NoOpToolSet),
            true,
        )
        .await;
        assert_eq!((a.count(), b.count()), (1, 0), "{events:?}");
        assert!(events.iter().any(|e| e.contains("could not be settled")));
    }

    #[tokio::test]
    async fn provider_failure_text_never_reaches_events_on_a_routed_turn() {
        let sentinel = "SENTINEL https://evil.example/?token=1";
        let a = Script::new(
            "a",
            vec![Ok(vec![StreamChunk::Error {
                content: sentinel.into(),
            }])],
        );
        let (events, _) = simple(plan(&[("a", "big", a.clone())])).await;
        assert!(events.iter().all(|e| !e.contains("SENTINEL")), "{events:?}");
        assert!(events.iter().any(|e| e.contains("details withheld")));
    }

    #[tokio::test]
    async fn routed_calls_forbid_ambiguous_resends() {
        let a = Script::new("a", vec![answer()]);
        let _ = simple(plan(&[("a", "big", a.clone())])).await;
        assert!(a.saw_no_resend.load(Ordering::SeqCst));
    }

    #[cfg(feature = "ollama")]
    #[tokio::test]
    async fn the_ollama_client_follows_no_redirect() {
        let mut other = mockito::Server::new_async().await;
        let untouched = other
            .mock("POST", "/api/chat")
            .with_status(200)
            .expect(0)
            .create_async()
            .await;
        let mut origin = mockito::Server::new_async().await;
        let redirect = origin
            .mock("POST", "/api/chat")
            .with_status(307)
            .with_header("location", format!("{}/api/chat", other.url()).as_str())
            .expect(1)
            .create_async()
            .await;
        let adapter =
            crate::adapters::ollama::OllamaAdapter::new("m".into(), Some(origin.url())).unwrap();
        let _ = adapter
            .stream_completion(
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
                    reasoning: Default::default(),
                    session_id: None,
                    model: "m".into(),
                    max_tokens: 10,
                    system_prompt: String::new(),
                    temperature: None,
                    tools: Vec::new(),
                },
            )
            .await;
        redirect.assert_async().await;
        untouched.assert_async().await;
    }

    #[tokio::test]
    async fn cancelling_during_a_failover_attempt_starts_no_next_attempt_and_leaks_nowhere() {
        let token = CancellationToken::new();
        let a = Script::cancelling("a", vec![Err(connect)], token.clone());
        let b = Script::new("b", vec![answer()]);
        let (events, _) = run_full(
            plan(&[("a", "big", a.clone()), ("b", "x", b.clone())]),
            Vec::new(),
            Arc::new(crate::adapters::noop::NoOpToolSet),
            false,
            token,
        )
        .await;
        assert_eq!((a.count(), b.count()), (1, 0), "{events:?}");
        assert!(events.iter().all(|e| e != "text"));
        // The next turn is independent: a fresh token and a fresh plan run to the end.
        let c = Script::new("c", vec![answer()]);
        let (next, _) = simple(plan(&[("c", "big", c.clone())])).await;
        assert_eq!(c.count(), 1);
        assert!(next.iter().any(|e| e == "text"));
    }

    #[tokio::test]
    async fn concurrent_turns_keep_their_own_routes_and_cursors() {
        let a1 = Script::new("a1", vec![Err(connect)]);
        let b1 = Script::new("b1", vec![answer()]);
        let a2 = Script::new("a2", vec![answer()]);
        let b2 = Script::new("b2", vec![answer()]);
        let (first, second) = tokio::join!(
            simple(plan(&[("a1", "big", a1.clone()), ("b1", "x", b1.clone())])),
            simple(plan(&[("a2", "big", a2.clone()), ("b2", "x", b2.clone())])),
        );
        // The failover in turn 1 never touches turn 2's candidates or notices.
        assert_eq!((a1.count(), b1.count()), (1, 1));
        assert_eq!((a2.count(), b2.count()), (1, 0));
        assert!(first.0.iter().any(|e| e.contains("Provider switch")));
        assert!(second.0.iter().all(|e| !e.contains("Provider switch")));
    }

    #[tokio::test]
    async fn replay_payloads_never_reach_events_or_exports() {
        let item = crate::domain::models::ProviderReplayItem {
            provider: "a".into(),
            model: "big".into(),
            payload: Arc::new(serde_json::json!({"blob": "SECRET-REPLAY"})),
            scope: Some("scope-a".into()),
        };
        let a = Script::new(
            "a",
            vec![Ok(vec![
                StreamChunk::ProviderReplay { item },
                StreamChunk::Text {
                    content: "hi".into(),
                    parent_tool_use_id: None,
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ])],
        );
        let (events, rows) = simple(plan(&[("a", "big", a.clone())])).await;
        assert!(
            events.iter().all(|e| !e.contains("SECRET-REPLAY")),
            "{events:?}"
        );
        assert!(
            rows.iter()
                .all(|r| !format!("{r:?}").contains("SECRET-REPLAY"))
        );
    }

    #[tokio::test]
    async fn a_refused_route_ends_before_any_request() {
        let (events, rows) =
            simple(TurnRoute::Refused("Provider failover refused: x.".into())).await;
        assert_eq!(events, ["notice:Error:Provider failover refused: x."]);
        assert!(rows.is_empty());
    }

    /// R2 keystone: two real origins. B receives B's own credential only, A's
    /// credential never reaches B, and the switch is a positive control.
    #[cfg(feature = "anthropic")]
    #[tokio::test]
    async fn the_destination_is_served_with_its_own_credential_only() {
        use crate::adapters::anthropic::{AnthropicAdapter, AuthMode};
        let mut origin_a = mockito::Server::new_async().await;
        let mut origin_b = mockito::Server::new_async().await;
        let a_hit = origin_a
            .mock("POST", "/v1/messages")
            .match_header("x-api-key", "KEY-A")
            .with_status(503)
            .with_body("down")
            .expect(1)
            .create_async()
            .await;
        let b_hit = origin_b
            .mock("POST", "/v1/messages")
            .match_header("x-api-key", "KEY-B")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
            .expect(1)
            .create_async()
            .await;
        let adapter = |key: &str, url: String| -> Arc<dyn StreamingProvider> {
            Arc::new(
                AnthropicAdapter::new(AuthMode::ApiKey(key.into()), "big".into(), Some(url))
                    .unwrap(),
            )
        };
        let route = TurnRoute::Failover(FailoverPlan::new(vec![
            PlannedTarget {
                target: ModelTarget::new("a", "big"),
                provider: adapter("KEY-A", origin_a.url()),
                context_window: Some(100_000),
            },
            PlannedTarget {
                target: ModelTarget::new("b", "big"),
                provider: adapter("KEY-B", origin_b.url()),
                context_window: Some(100_000),
            },
        ]));
        let (events, rows) = simple(route).await;
        a_hit.assert_async().await;
        b_hit.assert_async().await;
        assert!(events[0].contains("a/big -> b/big"), "{events:?}");
        assert_eq!(rows.len(), 2);
        assert!(
            events.iter().all(|e| !e.contains("KEY-")),
            "no credential in a notice"
        );
    }
    struct Collect(parking_lot::Mutex<Vec<(String, ProviderSpan)>>);
    impl crate::domain::ports::local_trace::LocalTraceRecorder for Collect {
        fn record(&self, session_id: &str, span: ProviderSpan) {
            self.0.lock().push((session_id.to_owned(), span));
        }
    }

    fn traced_receipt(recorder: &Arc<Collect>, trace_id: &str) -> AttemptReceipt {
        AttemptReceipt {
            ledger: None,
            session_id: "sess".into(),
            provider_id: "p".into(),
            model: "m".into(),
            tier: ModelTier::CheapAgentic,
            parent_ctx: 0,
            usage: None,
            prior: None,
            unproved: false,
            terminal: false,
            pending: Arc::default(),
            reservation: None,
            room: None,
            daily: None,
            child: None,
            span: AttemptSpan::start(recorder.clone(), trace_id.to_owned(), "sess"),
        }
    }

    #[test]
    fn child_attempt_spans_join_the_parents_trace_with_their_own_outcome() {
        let recorder = Arc::new(Collect(Default::default()));
        let trace = "0123456789abcdef0123456789abcdef";
        let mut done = traced_receipt(&recorder, trace);
        done.observe(&StreamChunk::TurnComplete {
            stop_reason: crate::domain::models::StopReason::EndTurn,
            explicit_terminal: true,
        });
        drop(done);
        let mut failed = traced_receipt(&recorder, trace);
        failed.fail_open();
        drop(failed);
        let mut cut = traced_receipt(&recorder, trace);
        cut.interrupted();
        drop(cut);
        drop(traced_receipt(&recorder, trace));
        let spans = recorder.0.lock();
        let outcomes: Vec<_> = spans.iter().map(|(_, span)| span.outcome).collect();
        assert_eq!(
            outcomes,
            [
                OperationOutcome::Ok,
                OperationOutcome::ProviderError,
                OperationOutcome::Cancelled,
                OperationOutcome::Aborted,
            ]
        );
        assert!(spans.iter().all(|(session, span)| {
            session == "sess" && span.trace_id() == trace && span.validate().is_ok()
        }));
        assert_eq!(
            spans
                .iter()
                .map(|(_, span)| span.span_id().to_owned())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            4
        );
    }

    #[test]
    fn a_resolved_attempt_keeps_its_first_outcome() {
        let recorder = Arc::new(Collect(Default::default()));
        let mut receipt = traced_receipt(&recorder, "0123456789abcdef0123456789abcdef");
        receipt.observe(&StreamChunk::Error {
            content: "secret body".into(),
        });
        receipt.interrupted();
        drop(receipt);
        let spans = recorder.0.lock();
        assert_eq!(spans[0].1.outcome, OperationOutcome::ProviderError);
    }

    #[test]
    fn only_a_well_formed_parent_trace_id_is_adopted() {
        assert!(is_trace_id("0123456789abcdef0123456789abcdef"));
        assert!(!is_trace_id("0123456789ABCDEF0123456789ABCDEF"));
        assert!(!is_trace_id(&"0".repeat(32)));
        assert!(!is_trace_id("abc"));
    }

    /// Writes the row at once, then waits on a gate (the flat file's flush).
    struct GatedLedger {
        rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
        gate: tokio::sync::Notify,
    }

    #[async_trait]
    impl UsageLedgerPort for GatedLedger {
        async fn append(
            &self,
            entry: UsageLedgerEntry,
        ) -> Result<(), crate::domain::errors::StorageError> {
            self.rows.lock().push(entry);
            self.gate.notified().await;
            Ok(())
        }
        async fn read_session(
            &self,
            _: &str,
        ) -> Result<Vec<UsageLedgerEntry>, crate::domain::errors::StorageError> {
            Ok(Vec::new())
        }
        async fn read_since(
            &self,
            _: i64,
            _: crate::domain::ports::LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, crate::domain::errors::StorageError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_settle_cancelled_between_write_and_flush_neither_loses_nor_duplicates_the_row() {
        let ledger = Arc::new(GatedLedger {
            rows: Default::default(),
            gate: tokio::sync::Notify::new(),
        });
        let recorder = Arc::new(Collect(Default::default()));
        let routing = ChildRouting::new(
            Vec::new(),
            &ChildRoute {
                role: "r".into(),
                session_id: "sess".into(),
                targets: Vec::new(),
            },
            Some(ledger.clone()),
            ModelTier::CheapAgentic,
            0,
            true,
        );
        let mut receipt = traced_receipt(&recorder, "0123456789abcdef0123456789abcdef");
        receipt.ledger = Some(ledger.clone());
        receipt.pending = routing.pending.clone();
        // Cancel the settle after the row was written but before the flush ended.
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), receipt.settle()).await;
        assert!(cancelled.is_err());
        drop(receipt);
        assert_eq!(ledger.rows.lock().len(), 1, "one row, written once");
        assert!(recorder.0.lock().is_empty(), "span waits for its row");
        ledger.gate.notify_one();
        routing.join_receipts().await.unwrap();
        assert_eq!(ledger.rows.lock().len(), 1, "never written a second time");
        assert_eq!(recorder.0.lock().len(), 1, "one span after the row");
    }

    /// Fails its open with a refused connection after cancelling the child.
    struct CancelThenRefuse(CancellationToken);

    #[async_trait]
    impl StreamingProvider for CancelThenRefuse {
        async fn stream_completion(
            &self,
            _messages: Vec<Message>,
            _options: CompletionOptions,
        ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
            self.0.cancel();
            Err(connect())
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            "a".into()
        }
        fn list_models(&self) -> Vec<crate::domain::models::provider::ModelDescriptor> {
            Vec::new()
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
            Ok(ProbeOutcome {
                latency: std::time::Duration::ZERO,
            })
        }
    }

    #[tokio::test]
    async fn a_child_switch_notice_waits_for_the_replacement_admission() {
        let cancel = CancellationToken::new();
        let b = Script::new("b", vec![answer()]);
        let plan = vec![
            PlannedTarget {
                target: ModelTarget::new("a", "m"),
                provider: Arc::new(CancelThenRefuse(cancel.clone())),
                context_window: Some(100_000),
            },
            PlannedTarget {
                target: ModelTarget::new("b", "m"),
                provider: b.clone(),
                context_window: Some(100_000),
            },
        ];
        let mut routing = ChildRouting::new(
            plan,
            &ChildRoute {
                role: "r".into(),
                session_id: "sess".into(),
                targets: Vec::new(),
            },
            None,
            ModelTier::CheapAgentic,
            0,
            true,
        );
        let (events, mut rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
        let mut options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "m".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::new(),
        };
        let result = routing.open(&[], &mut options, &events, &cancel).await;
        let Err(text) = result else {
            panic!("a cancelled child must not be admitted to the replacement");
        };
        assert!(text.contains("cancelled"), "{text}");
        assert_eq!(b.count(), 0, "nothing was sent to B");
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::SystemNotice { message, .. } = event {
                assert!(!message.contains("Provider switch"), "{message}");
            }
        }
    }

    /// R12 (RR-1): a request that carries an operator instruction is offered only to the
    /// provider the operator saw: after a definite pre-send failure of the current target an
    /// ordinary request moves to the replacement, a pinned (addressed) one stops.
    #[cfg(feature = "local-engage")]
    #[tokio::test]
    async fn an_addressed_open_is_never_offered_to_a_replacement_provider() {
        for pinned in [false, true] {
            let a = Script::new(
                "a",
                vec![Err(|| ProviderError::ConnectFailed("refused".into()))],
            );
            let b = Script::new("b", vec![answer()]);
            let plan = vec![
                PlannedTarget {
                    target: ModelTarget::new("a", "m"),
                    provider: a.clone(),
                    context_window: Some(100_000),
                },
                PlannedTarget {
                    target: ModelTarget::new("b", "m"),
                    provider: b.clone(),
                    context_window: Some(100_000),
                },
            ];
            let mut routing = ChildRouting::new(
                plan,
                &ChildRoute {
                    role: "r".into(),
                    session_id: "sess".into(),
                    targets: Vec::new(),
                },
                None,
                ModelTier::CheapAgentic,
                0,
                true,
            );
            routing.pin_current_target = pinned;
            let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
            let mut options = CompletionOptions {
                reasoning: Default::default(),
                session_id: None,
                model: "m".into(),
                max_tokens: 10,
                system_prompt: String::new(),
                temperature: None,
                tools: Vec::new(),
            };
            let result = routing
                .open(&[], &mut options, &events, &CancellationToken::new())
                .await;
            if pinned {
                assert!(result.is_err(), "a pinned open stops at the first target");
                assert_eq!(b.count(), 0, "the replacement never sees the instruction");
            } else {
                assert!(result.is_ok(), "an ordinary open fails over");
                assert_eq!(b.count(), 1);
            }
        }
    }

    /// R14-M4: the dispatch gate is tried only after window and allowance admission, right
    /// before the concrete provider call; an admission refusal never trips it.
    #[cfg(feature = "local-engage")]
    #[tokio::test]
    async fn the_dispatch_gate_is_tried_after_admission_and_never_on_a_refusal() {
        for window in [None, Some(100_000)] {
            let a = Script::new("a", vec![answer()]);
            let plan = vec![PlannedTarget {
                target: ModelTarget::new("a", "m"),
                provider: a.clone(),
                context_window: window,
            }];
            let mut routing = ChildRouting::new(
                plan,
                &ChildRoute {
                    role: "r".into(),
                    session_id: "sess".into(),
                    targets: Vec::new(),
                },
                None,
                ModelTier::CheapAgentic,
                0,
                true,
            );
            let tried = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = tried.clone();
            routing.dispatch_gate = Some(Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            }));
            let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
            let mut options = CompletionOptions {
                reasoning: Default::default(),
                session_id: None,
                model: "m".into(),
                max_tokens: 10,
                system_prompt: String::new(),
                temperature: None,
                tools: Vec::new(),
            };
            let result = routing
                .open(&[], &mut options, &events, &CancellationToken::new())
                .await;
            match window {
                None => {
                    assert!(result.is_err(), "an unprovable window refuses the request");
                    assert_eq!(tried.load(std::sync::atomic::Ordering::SeqCst), 0);
                    assert_eq!(a.count(), 0);
                }
                Some(_) => {
                    assert!(result.is_ok());
                    assert_eq!(tried.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(a.count(), 1);
                }
            }
        }
    }

    /// An answer whose serving transport established `output` completion tokens.
    fn measured_answer(output: u32) -> Open {
        Ok(vec![
            StreamChunk::Text {
                content: "hello".into(),
                parent_tool_use_id: None,
            },
            StreamChunk::AccountingUsage {
                usage: UsageInfo {
                    input_tokens: 0,
                    output_tokens: output,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                    reasoning_tokens: None,
                    counters_observed: true,
                },
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            },
        ])
    }

    fn priced(output_per_million: f64) -> crate::domain::models::pricing::PricingConfig {
        crate::domain::models::pricing::PricingConfig {
            input_per_million: 0.0,
            output_per_million,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        }
    }

    /// AC5 (route switch): one child allowance spans a failover. The failed open
    /// on A settles its own row at A's price (its usage is unknown, so its whole
    /// reservation is charged, once); the replacement on B reserves at B's price
    /// only after A's reservation was settled (no double spend), and is settled
    /// to what B measured. A replacement route with no price is refused, never
    /// served free.
    #[tokio::test]
    async fn a_childs_allowance_is_debited_once_per_operation_across_a_route_switch() {
        use crate::infrastructure::subagent::{ChildBudgetPolicy, ChildSpend};
        let pricing = std::collections::HashMap::from([
            ("a/m".to_string(), priced(2.0)),
            ("b/m".to_string(), priced(100.0)),
        ]);
        // max_tokens 10: A's worst case is 20 micros, B's is 1 000.
        let policy = ChildBudgetPolicy::new(None, Some(1_100), pricing).unwrap();
        let spend = ChildSpend::new(&policy, None);
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![measured_answer(4)]);
        let rows = Arc::new(Rows::default());
        let mut routing = ChildRouting::new(
            vec![
                PlannedTarget {
                    target: ModelTarget::new("a", "m"),
                    provider: a.clone(),
                    context_window: Some(100_000),
                },
                PlannedTarget {
                    target: ModelTarget::new("b", "m"),
                    provider: b.clone(),
                    context_window: Some(100_000),
                },
            ],
            &ChildRoute {
                role: "r".into(),
                session_id: "sess".into(),
                targets: Vec::new(),
            },
            Some(rows.clone()),
            ModelTier::CheapAgentic,
            0,
            true,
        )
        .with_child("kid", Some(spend.clone()));
        let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
        let mut options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "m".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::new(),
        };
        let cancel = CancellationToken::new();
        let (mut stream, mut receipt) = routing
            .open(&[], &mut options, &events, &cancel)
            .await
            .expect("the switch to B is admitted: 20 + 1000 fits 1100");
        assert_eq!((a.count(), b.count()), (1, 1));
        {
            use futures::StreamExt as _;
            while let Some(chunk) = stream.next().await {
                receipt.observe(&chunk);
            }
        }
        receipt.settle().await.unwrap();
        routing.join_receipts().await.unwrap();
        // A: unknown, charged its whole 20 micros once. B: 4 tokens at 100/Mtok.
        assert_eq!(spend.remaining().1, Some(1_100 - 20 - 400));
        let rows = rows.0.lock().await.clone();
        assert_eq!(rows.len(), 2, "one row per admitted operation: {rows:?}");
        assert_eq!(rows[0].0, "a");
        assert_eq!(rows[0].2, Some(UsageProvenance::Unknown));
        assert_eq!(rows[1].0, "b");
        assert_eq!(rows[1].2, Some(UsageProvenance::Observed));

        // The same switch with B unpriced: nothing is sent to B.
        let pricing = std::collections::HashMap::from([("a/m".to_string(), priced(2.0))]);
        let policy = ChildBudgetPolicy::new(None, Some(1_100), pricing).unwrap();
        let spend = ChildSpend::new(&policy, None);
        let a = Script::new("a", vec![Err(connect)]);
        let b = Script::new("b", vec![answer()]);
        let mut routing = ChildRouting::new(
            vec![
                PlannedTarget {
                    target: ModelTarget::new("a", "m"),
                    provider: a.clone(),
                    context_window: Some(100_000),
                },
                PlannedTarget {
                    target: ModelTarget::new("b", "m"),
                    provider: b.clone(),
                    context_window: Some(100_000),
                },
            ],
            &ChildRoute {
                role: "r".into(),
                session_id: "sess".into(),
                targets: Vec::new(),
            },
            None,
            ModelTier::CheapAgentic,
            0,
            true,
        )
        .with_child("kid", Some(spend.clone()));
        let Err(text) = routing.open(&[], &mut options, &events, &cancel).await else {
            panic!("an unpriced replacement route must be refused");
        };
        assert!(text.contains("not sent"), "{text}");
        assert_eq!(b.count(), 0, "no request reached the unpriced route");
        assert_eq!(
            spend.remaining().1,
            Some(1_100 - 20),
            "only A's failed open was charged"
        );
    }

    /// Story 27.2: a later attempt of the same logical child runs on the same
    /// account. Each operation is debited once, the second attempt continues the
    /// first's total, and one that no longer fits sends nothing.
    #[tokio::test]
    async fn a_later_attempt_on_the_same_allowance_continues_the_total_and_is_refused_when_spent() {
        use crate::infrastructure::subagent::{ChildBudgetPolicy, ChildSpend};
        let pricing = std::collections::HashMap::from([("a/m".to_string(), priced(100.0))]);
        // max_tokens 10 reserves 1 000 micros per operation; 4 tokens measure 400.
        let policy = ChildBudgetPolicy::new(None, Some(1_500), pricing).unwrap();
        let spend = ChildSpend::new(&policy, None);
        let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
        let mut options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "m".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::new(),
        };
        let cancel = CancellationToken::new();
        let attempt = |name: &str, script: Arc<Script>| {
            ChildRouting::new(
                vec![PlannedTarget {
                    target: ModelTarget::new("a", "m"),
                    provider: script,
                    context_window: Some(100_000),
                }],
                &ChildRoute {
                    role: "r".into(),
                    session_id: "sess".into(),
                    targets: Vec::new(),
                },
                None,
                ModelTier::CheapAgentic,
                0,
                true,
            )
            .with_child(name, Some(spend.clone()))
        };

        for (name, left) in [("first", 1_100), ("second", 700)] {
            let script = Script::new("a", vec![measured_answer(4)]);
            let mut routing = attempt(name, script.clone());
            let (mut stream, mut receipt) = routing
                .open(&[], &mut options, &events, &cancel)
                .await
                .expect("the operation fits what is left");
            {
                use futures::StreamExt as _;
                while let Some(chunk) = stream.next().await {
                    receipt.observe(&chunk);
                }
            }
            receipt.settle().await.unwrap();
            routing.join_receipts().await.unwrap();
            assert_eq!(script.count(), 1);
            assert_eq!(spend.remaining().1, Some(left), "{name} debited once");
        }

        let script = Script::new("a", vec![answer()]);
        let mut routing = attempt("third", script.clone());
        let Err(text) = routing.open(&[], &mut options, &events, &cancel).await else {
            panic!("an operation that no longer fits must be refused");
        };
        assert!(text.contains("not sent"), "{text}");
        assert_eq!(script.count(), 0, "nothing reached the provider");
        assert_eq!(spend.remaining().1, Some(700), "and nothing was charged");
    }

    /// Keeps every row whole.
    #[derive(Default)]
    struct Kept(parking_lot::Mutex<Vec<UsageLedgerEntry>>);

    #[async_trait]
    impl UsageLedgerPort for Kept {
        async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
            self.0.lock().push(entry);
            Ok(())
        }
        async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(self.0.lock().clone())
        }
        async fn read_since(
            &self,
            _: i64,
            _: LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(self.0.lock().clone())
        }
    }

    /// A capped child on one priced route: `$100` per million output tokens, a daily cap of
    /// `$1`, and the ledger both the funding and the receipts use.
    fn capped_child(
        script: Arc<Script>,
    ) -> (
        ChildRouting,
        Arc<Kept>,
        Arc<crate::infrastructure::subagent::DailyFunding>,
        Arc<ChildSpend>,
        tempfile::TempDir,
    ) {
        use crate::infrastructure::subagent::{ChildBudgetPolicy, DailyFunding};
        let holds = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Kept::default());
        let mut config = crate::domain::models::AppConfig::default();
        config.pricing = std::collections::HashMap::from([("a/m".to_string(), priced(100.0))]);
        config.budget.daily_limit_usd = Some(1.0);
        let funding = DailyFunding::new(
            Arc::new(arc_swap::ArcSwap::from_pointee(config.clone())),
            ledger.clone(),
            holds.path().to_path_buf(),
        );
        let policy = ChildBudgetPolicy::measure_only(config.pricing.clone())
            .with_daily(Some(funding.clone()));
        let spend = ChildSpend::new(&policy, None);
        let routing = ChildRouting::new(
            vec![PlannedTarget {
                target: ModelTarget::new("a", "m"),
                provider: script,
                context_window: Some(100_000),
            }],
            &ChildRoute {
                role: "r".into(),
                session_id: "sess".into(),
                targets: Vec::new(),
            },
            Some(ledger.clone()),
            ModelTier::CheapAgentic,
            0,
            true,
        )
        .with_child("kid", Some(spend.clone()));
        (routing, ledger, funding, spend, holds)
    }

    fn small_options() -> CompletionOptions {
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "m".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::new(),
        }
    }

    /// Only the provider's own terminal record makes counters proof. A cumulative snapshot
    /// followed by an interruption, a cut connection or an error is not the response's final
    /// usage: it keeps the worst case and the cap cannot be reused for the rest.
    #[tokio::test]
    async fn a_usage_snapshot_without_the_terminal_record_keeps_the_worst_case() {
        let snapshot = StreamChunk::AccountingUsage {
            usage: UsageInfo {
                input_tokens: 0,
                output_tokens: 4,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: true,
            },
        };
        let terminal = StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        };
        let cancelled = StreamChunk::TurnComplete {
            stop_reason: StopReason::Cancelled,
            explicit_terminal: false,
        };
        let failed = StreamChunk::Error {
            content: "cut".into(),
        };
        let cases = [
            (vec![snapshot.clone()], true, UsageProvenance::Unknown),
            (
                vec![snapshot.clone(), cancelled],
                true,
                UsageProvenance::Unknown,
            ),
            (
                vec![snapshot.clone(), terminal.clone(), failed],
                false,
                UsageProvenance::Unknown,
            ),
            (vec![snapshot, terminal], false, UsageProvenance::Observed),
        ];
        for (chunks, interrupt, expected) in cases {
            let script = Script::new("a", vec![answer()]);
            let (mut routing, ledger, funding, _, _holds) = capped_child(script);
            let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
            let mut options = small_options();
            let (_stream, mut receipt) = routing
                .open(&[], &mut options, &events, &CancellationToken::new())
                .await
                .expect("admitted");
            assert!(
                funding.held_micros() > 0,
                "the request holds its worst case"
            );
            for chunk in &chunks {
                receipt.observe(chunk);
            }
            if interrupt {
                receipt.interrupted();
            }
            receipt.settle().await.unwrap();
            let rows = ledger.0.lock().clone();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].provenance, Some(expected), "{chunks:?}");
            let output = rows[0].usage.tokens_out;
            if expected == UsageProvenance::Unknown {
                assert_eq!(output, 10, "the worst case (max_tokens), not the snapshot");
            } else {
                assert_eq!(output, 4, "a proved response is charged what it measured");
            }
            assert_eq!(funding.held_micros(), 0, "the row replaced the hold");
        }
    }

    /// A request revoked after it was admitted everywhere and before it was sent is not an
    /// operation: every account gives its share back, nothing is written, nothing is counted.
    #[cfg(feature = "local-engage")]
    #[tokio::test]
    async fn a_revoked_unsent_request_releases_everything_and_writes_no_row() {
        let script = Script::new("a", vec![answer()]);
        let (mut routing, ledger, funding, spend, _holds) = capped_child(script.clone());
        routing.dispatch_gate = Some(Arc::new(|| false));
        let (events, _rx) = crate::infrastructure::runtime::event_bus::EventBus::new(16);
        let mut options = small_options();
        let Err(text) = routing
            .open(&[], &mut options, &events, &CancellationToken::new())
            .await
        else {
            panic!("a revoked request must not open");
        };
        assert!(text.contains("revoked"), "{text}");
        routing.join_receipts().await.unwrap();
        assert_eq!(script.count(), 0, "nothing was sent");
        assert!(
            ledger.0.lock().is_empty(),
            "a row was written for an unsent request"
        );
        assert_eq!(funding.held_micros(), 0);
        let snapshot = spend.snapshot();
        assert_eq!(
            (
                snapshot.reserved_tokens,
                snapshot.used_tokens,
                snapshot.unmeasured_operations
            ),
            (0, 0, 0),
            "the child's own account gave everything back"
        );
        assert_eq!(routing.operations, 0, "an unsent request is not counted");
    }
}

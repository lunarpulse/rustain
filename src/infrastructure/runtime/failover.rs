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
use crate::domain::models::provider::ModelCapability;
use crate::domain::models::{
    CompletionOptions, EscalationReason, FailoverConfig, Message, ModelTarget, ModelTier,
    NoticeLevel, StreamChunk, TokenUsage, UsageInfo, UsageLedgerEntry, UsageProvenance,
};
use crate::domain::ports::{StreamingProvider, UsageLedgerPort};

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
    chars.div_ceil(4) + images * IMAGE_TOKENS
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
    let mut planned = Vec::with_capacity(targets.len());
    for target in targets {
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
        if tools_needed
            && descriptor.is_some_and(|descriptor| {
                !descriptor.capabilities.contains(&ModelCapability::ToolUse)
            })
        {
            return Err(format!(
                "{target} does not support the tool use this turn needs"
            ));
        }
        let context_window = model_window(delegate.as_ref(), &target.model);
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
                Some(window) if estimated_request_tokens(messages, options) > window as usize => {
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
        match plan_targets(provider, &chain, tools_needed) {
            Ok(targets) => Self::Failover(FailoverPlan { targets }),
            Err(reason) => Self::Refused(format!(
                "{}: {reason}.",
                crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
            )),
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
    subject: String,
    session_id: String,
    ledger: Option<Arc<dyn UsageLedgerPort>>,
    tier: ModelTier,
    parent_ctx: u32,
}

impl ChildRouting {
    pub fn new(
        targets: Vec<PlannedTarget>,
        route: &ChildRoute,
        ledger: Option<Arc<dyn UsageLedgerPort>>,
        tier: ModelTier,
        parent_ctx: u32,
    ) -> Self {
        Self {
            plan: FailoverPlan { targets },
            cursor: 0,
            latched: false,
            subject: format!("subagent '{}'", route.role),
            session_id: route.session_id.clone(),
            ledger,
            tier,
            parent_ctx,
        }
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
    ) -> Result<(BoxStream<'static, StreamChunk>, AttemptReceipt), String> {
        loop {
            let planned = &self.plan.targets[self.cursor];
            if self.cursor > 0 {
                options.model.clone_from(&planned.target.model);
            }
            if let Some(window) = planned.context_window
                && estimated_request_tokens(messages, options) > window as usize
            {
                return Err(self.stop(
                    events,
                    &StopCause::Refused("the request does not fit its context window"),
                ));
            }
            let mut receipt = self.receipt(planned, &options.model);
            match planned
                .provider
                .stream_completion(messages.to_vec(), options.clone())
                .await
            {
                Ok(stream) => return Ok((stream, receipt)),
                Err(error) => {
                    // The failed open is an admitted operation: it settles one row
                    // whose usage is unknown, never zero and never the winner's.
                    receipt.settle().await;
                    match self
                        .plan
                        .next(self.cursor, &error, self.latched, messages, options)
                    {
                        Next::Switch(reason) => {
                            let from = &self.plan.targets[self.cursor].target;
                            let to = &self.plan.targets[self.cursor + 1].target;
                            self.notify(
                                events,
                                NoticeLevel::Advisory,
                                render_switch(Some(&self.subject), from, to, reason),
                            );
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

    fn receipt(&self, planned: &PlannedTarget, model: &str) -> AttemptReceipt {
        AttemptReceipt {
            ledger: self.ledger.clone(),
            session_id: self.session_id.clone(),
            provider_id: planned.provider.provider_id(),
            model: model.to_owned(),
            tier: self.tier,
            parent_ctx: self.parent_ctx,
            usage: None,
            unproved: false,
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
    /// An abandoned internal retry spent usage this receipt cannot attribute.
    unproved: bool,
}

impl AttemptReceipt {
    pub fn observe(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::Usage { usage, .. } => self.usage = Some(usage.clone()),
            StreamChunk::AccountingUsage { usage } if usage.counters_observed => {
                self.usage = Some(usage.clone());
            }
            StreamChunk::AccountingRetry { .. } => self.unproved = true,
            _ => {}
        }
    }

    fn entry(&self) -> UsageLedgerEntry {
        let observed = !self.unproved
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
            usage: match &self.usage {
                Some(usage) => TokenUsage::from_usage(usage, self.parent_ctx),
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
        }
    }

    /// Write the row now and disarm the drop write.
    pub async fn settle(&mut self) {
        if let Some(ledger) = self.ledger.take()
            && let Err(error) = ledger.append(self.entry()).await
        {
            tracing::warn!("child usage receipt could not be appended: {error}");
        }
    }
}

impl Drop for AttemptReceipt {
    fn drop(&mut self) {
        let Some(ledger) = self.ledger.take() else {
            return;
        };
        let entry = self.entry();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = ledger.append(entry).await {
                    tracing::warn!("child usage receipt could not be appended: {error}");
                }
            });
        }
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
        })
    }

    fn router(entries: Vec<Arc<dyn StreamingProvider>>) -> Catalogue {
        Catalogue {
            id: "router".into(),
            models: Vec::new(),
            delegates: entries,
            stale: false,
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
        let router = catalogue();
        let missing = config(vec![ModelTarget::new("ghost", "m")]);
        let TurnRoute::Refused(text) = TurnRoute::resolve(&missing, &router, "big", false) else {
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

use async_trait::async_trait;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::domain::models::{
    AgentId, AgentLaunchSpec, Capability, CapabilityError, CapabilityFlag, CapabilityId,
    CapabilityToken, ProviderCapabilities, ToolResult, TraceContext, TransportKind,
};
use crate::domain::ports::{AuthorityProvider, CapabilityProvider};
use crate::domain::services::launch_spec_builder::LaunchSpecBuilder;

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
            #[cfg(feature = "session-visit")]
            session_history: None,
        }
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

    /// Only the composite adapter's trusted, interactive scheduler route uses this entry.
    #[cfg(feature = "session-visit")]
    pub(crate) async fn invoke_interactive_task(
        &self,
        root: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, CapabilityError> {
        self.invoke_reported_task(input, cancel, Some(root)).await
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
                description: "Dispatch an isolated subagent task and return the final result text (bounded 8 KB tail).".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "description": { "type": "string", "description": "Short description of the task" },
                        "prompt": { "type": "string", "description": "Full prompt to send to the subagent" },
                        "subagent_type": { "type": "string", "description": "Agent definition name (from .claude/agents/); omit for default worker" },
                        "task_id": { "type": "string", "description": "Optional session id for resuming a prior task" },
                        "tier_hint": { "type": "string", "description": "Optional model tier hint (e.g. 'cheap', 'flagship')" }
                    },
                    "required": ["description", "prompt"]
                }),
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
        match id.tool.as_str() {
            "task" => {
                #[cfg(feature = "session-visit")]
                {
                    self.invoke_reported_task(input, cancel, None).await
                }
                #[cfg(not(feature = "session-visit"))]
                self.invoke_task(input, cancel).await
            }
            "read_task_output" => self.invoke_read_task_output(input, cancel).await,
            // Legacy per-agent capabilities (discovered agents)
            _ => self.invoke_legacy_agent(id, input, cancel).await,
        }
    }
}

impl SubagentProvider {
    #[cfg(feature = "session-visit")]
    async fn invoke_reported_task(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
        visit_root: Option<&str>,
    ) -> Result<ToolResult, CapabilityError> {
        let mut capture = TaskCapture::default();
        let mut result = self
            .invoke_task(input, cancel, visit_root, &mut capture)
            .await?;
        result.content = match capture.link {
            Some(link) => frame_visit(&result.content, link),
            None => result.content,
        };
        Ok(result)
    }

    async fn invoke_task(
        &self,
        mut input: serde_json::Value,
        cancel: CancellationToken,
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
        // Q-6 AC3: the per-call context in the input JSON is written only by
        // `CompositeToolsetAdapter::invoke_subagent` from the call's own invocation.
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
        let parent = match crate::domain::models::DelegationRestrictions::take_from_rail(&mut input)
        {
            Ok(parent) => parent,
            Err(error) => {
                tracing::error!(
                    %error,
                    "Refusing delegation: parent restriction present but unreadable"
                );
                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: format!(
                        "Subagent launch refused: the parent's {} restriction could not be read, so the child cannot be proven no wider than its parent ({error})",
                        error.axis.label()
                    ),
                    is_error: true,
                    images: Vec::new(),
                });
            }
        };
        let conversation_id = input.get("__conversation_id").and_then(|v| v.as_str());
        #[cfg(feature = "session-visit")]
        let conversation_id = visit_root.or(conversation_id);
        let conversation_id = conversation_id.unwrap_or("").to_owned();
        // Remove internal fields before they pollute the tool payload
        let _ = input.as_object_mut().map(|m| {
            m.remove("__parent_ctx_tokens");
            m.remove("__parent_trace");
            m.remove("__parent_effort");
            m.remove("__conversation_id");
        });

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

        // 2. Resolve agent definition
        let agent_def = if let Some(stype) = subagent_type {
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

        let model_route = match self.child_route(&agent_def, &effective_model, &conversation_id) {
            Ok(route) => route,
            Err(refusal) => {
                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: refusal,
                    is_error: true,
                    images: Vec::new(),
                });
            }
        };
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
                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: format!(
                        "Subagent launch rejected: parent context ({} tokens) exceeds 50% of remaining budget ({} tokens).",
                        parent_ctx_tokens, parent_remaining
                    ),
                    is_error: true,
                    images: Vec::new(),
                });
            }
        }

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
        let mut spec = LaunchSpecBuilder::from_task_tool(
            &inherited_prompt,
            &agent_def,
            &effective_model,
            tier,
            parent_ctx_tokens,
            parent_trace,
            &parent,
        );
        spec.effort =
            crate::domain::models::reasoning::child_effort(parent_effort, agent_def.effort);
        let routed = model_route.is_some();
        if let Some(route) = model_route {
            spec.effective_model.clone_from(&route.targets[0].model);
            spec.model_route = Some(route);
        }

        if spec.isolated && self.isolated_direct_refused {
            return Ok(ToolResult {
                tool_use_id: String::new(),
                content: "Isolated direct tasks are unavailable with worktree isolation: \
                          their changes have no durable review path here. Run them through a \
                          fan-out, or use scratch isolation."
                    .into(),
                is_error: true,
                images: Vec::new(),
            });
        }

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
        // Counted under the launching session, not one shared root parent.
        let launch = self.runner.launch(spec, cancel.clone(), None, attempt);
        let launched = if conversation_id.is_empty() {
            launch.await
        } else {
            crate::domain::ports::LAUNCH_PARENT
                .scope(format!("session:{conversation_id}"), launch)
                .await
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

        // Story 23.7 (AC3): the direct path has no review-artifact store, so an
        // isolated child's change is consumed here and never reported as a plain
        // success: an empty change is an explicit discard; a worktree patch or a
        // failed capture is surfaced, and the unconfirmed checkout is retained.
        let mut capture_problem: Option<&'static str> = None;
        if let Some(diff_rx) = handle.isolation_diff_rx.take() {
            match tokio::time::timeout(std::time::Duration::from_secs(30), diff_rx).await {
                Ok(Ok(diff)) if diff.is_empty() => {
                    self.runner.release_capture(&handle.agent_id).await;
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
                Some(crate::domain::models::NodeState::Failed)
                    | Some(crate::domain::models::NodeState::Cancelled)
            );

        // 9. Read spool tail
        let mut content = match self.spool.read_tail(&handle.task_id, 8192).await {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => {
                if is_error {
                    format!(
                        "Subagent terminated with status: {:?}",
                        last_status.unwrap_or(crate::domain::models::NodeState::Failed)
                    )
                } else {
                    "(subagent completed with no output)".into()
                }
            }
            Err(e) => {
                tracing::warn!(task_id = %handle.task_id, error = %e, "Failed to read spool tail");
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

        if self.registry.status_rx(&handle.agent_id).await.is_some()
            && predecessor.is_none()
            && let Err(error) = self
                .registry
                .bind_alias(&handle.agent_id, stable_alias.clone())
                .await
        {
            return Ok(map_subagent_error(error));
        }
        self.completed_tasks.write().await.insert(
            stable_alias,
            CompletedTask {
                agent_id: handle.agent_id.clone(),
                generated_task_id: handle.task_id.clone(),
            },
        );

        // Clean up running task tracking
        {
            let mut running_guard = self.running_tasks.write().await;
            running_guard.retain(|_, v| v.generated_task_id != handle.task_id);
        }

        // D2: structured JSON bypass — if the spool tail contains structured JSON,
        // return a pointer instead of the truncated tail
        let final_content =
            apply_structured_json_bypass(&content, &handle.task_id, &self.spool).await;

        // Record per-call TokenUsage to ledger (P3 fix: uses conversation_id from input)
        {
            let ledger_guard = self.ledger.read().await;
            // A routed child writes one real receipt per admitted attempt itself.
            if let Some(ref ledger) = *ledger_guard {
                if !conversation_id.is_empty() && !routed {
                    let tokens_in = prompt.len() as u32 / 4;
                    let tokens_out = content.len() as u32 / 4;
                    let entry = crate::domain::models::usage::UsageLedgerEntry {
                        child: None,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        session_id: conversation_id.clone(),
                        conversation_id: conversation_id.clone(),
                        provider_id: "subagent".into(),
                        model: effective_model.clone(),
                        tier,
                        step_kind: Some(crate::domain::models::StepKind::Plan),
                        escalation_reason: crate::domain::models::router::EscalationReason::None,
                        usage: crate::domain::models::usage::TokenUsage {
                            tokens_in,
                            tokens_out,
                            parent_ctx: parent_ctx_tokens,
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

    async fn invoke_read_task_output(
        &self,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, CapabilityError> {
        let task_id = input
            .get("task_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CapabilityError::InvocationFailed("subagent".into(), "Missing 'task_id'".into())
            })?;
        if let Err(err) = self
            .validate_authority(CapabilityFlag::ReadFs, &AgentId::root())
            .await
        {
            return Ok(ToolResult {
                tool_use_id: String::new(),
                content: format!("Task output read rejected by authority: {err}"),
                is_error: true,
                images: Vec::new(),
            });
        }

        let range = input.get("range").and_then(|v| v.as_str());

        // P11 fix: distinguish not-found from empty by checking file existence first
        let content = if let Some(range_str) = range {
            let (offset, len) = parse_byte_range(range_str)?;
            if cancel.is_cancelled() {
                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: "Read cancelled".into(),
                    is_error: true,
                    images: Vec::new(),
                });
            }
            match self.spool.pread(task_id, offset, len).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: format!("Task '{}' not found (no spool file)", task_id),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
                Err(e) => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: format!("Failed to read task output: {}", e),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
            }
        } else {
            if cancel.is_cancelled() {
                return Ok(ToolResult {
                    tool_use_id: String::new(),
                    content: "Read cancelled".into(),
                    is_error: true,
                    images: Vec::new(),
                });
            }
            match self.spool.read_full(task_id).await {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: format!("Task '{}' not found (no spool file)", task_id),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
                Err(e) => {
                    return Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: format!("Failed to read task output: {}", e),
                        is_error: true,
                        images: Vec::new(),
                    });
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
        #[cfg(feature = "session-visit")]
        {
            self.invoke_task(task_input, cancel, None, &mut TaskCapture::default())
                .await
        }
        #[cfg(not(feature = "session-visit"))]
        self.invoke_task(task_input, cancel).await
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

    /// AC2 (b): the front door `invoke_interactive_task` grants a live Visit attempt at launch;
    /// dropping the pending invocation (a cancelled turn) runs `LiveVisit::drop`, which must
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

        let mut invocation = Box::pin(provider.invoke_interactive_task(
            "root-a",
            serde_json::json!({"description": "parked", "prompt": "never finishes"}),
            CancellationToken::new(),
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

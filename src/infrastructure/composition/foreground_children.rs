//! The foreground child-agent composition both hosts share (Story 26.11).
//!
//! The standalone terminal and the daemon start a child the same way: one
//! [`InProcessSubagentRunner`] over the host's own provider, tools, approval runtime and
//! ledger, bound with the model router, spool and node tree into one [`SubagentProvider`], the
//! `task` tool. This module is that one construction. What a host adds on top (isolation,
//! external agents, orchestration in the terminal; a launch gate in the daemon) is added to the
//! values it returns, never by a second runner or a second tool.

use std::sync::Arc;

use crate::adapters::subagent::{InProcessSubagentRunner, SubagentProvider};
use crate::domain::models::{AppConfig, CapabilityToken, SandboxPolicy};
use crate::domain::ports::{
    AuthorityProvider, ProviderInfoPort, StoragePort, StreamingProvider, ToolSetPort,
    UsageLedgerPort,
};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::tool_scheduler::ToolScheduler;
use crate::infrastructure::runtime::event_bus::EventBus;
use crate::infrastructure::subagent::{ChildBudgetPolicy, NodeTree, SubagentSpool};

/// The model-info adapter of the live provider layer: the router and registry the child's
/// model resolution reads.
pub struct ModelInfo {
    router: Arc<crate::adapters::provider::ProviderRouter>,
    registry: Arc<crate::adapters::provider::ProviderRegistry>,
}

impl ModelInfo {
    pub fn new(
        router: Arc<crate::adapters::provider::ProviderRouter>,
        registry: Arc<crate::adapters::provider::ProviderRegistry>,
    ) -> Self {
        Self { router, registry }
    }
}

impl ProviderInfoPort for ModelInfo {
    fn active_delegate_id(&self) -> String {
        self.router.active_delegate_id()
    }
    fn get_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<crate::domain::models::provider::ModelDescriptor> {
        self.registry.get_model(provider_id, model_id)
    }
    fn get_model_provider(&self, model_id: &str, prefer: Option<&str>) -> Option<String> {
        self.registry.get_model_provider(model_id, prefer)
    }
    fn list_providers(&self) -> Vec<crate::domain::models::provider::ProviderDescriptor> {
        self.registry.list_providers()
    }
    fn list_models_by_provider(
        &self,
        provider_id: &str,
    ) -> Vec<crate::domain::models::provider::ModelDescriptor> {
        self.registry.list_models_by_provider(provider_id)
    }
    fn list_locked_providers(&self) -> Vec<crate::domain::models::provider::LockedProvider> {
        self.registry.list_locked()
    }
    fn discovery_status(
        &self,
        provider_id: &str,
    ) -> Option<crate::domain::models::provider::DiscoveryStatus> {
        self.registry.discovery_status(provider_id)
    }
    fn sign_in_hint(&self, provider_id: &str) -> Option<String> {
        self.registry.sign_in_hint(provider_id)
    }
    fn get_provider(&self, provider_id: &str) -> Option<Arc<dyn StreamingProvider>> {
        self.router.get_provider(provider_id)
    }
    fn set_active_provider(
        &self,
        provider_id: &str,
    ) -> Result<(), crate::domain::errors::ProviderError> {
        self.router.set_active(provider_id)
    }
    fn now_unix(&self) -> i64 {
        crate::infrastructure::clock_util::now_unix()
    }
    fn today_start_unix_ms(&self) -> i64 {
        crate::infrastructure::clock_util::today_start_unix_ms()
    }
}

/// What a host hands the runner: its own provider, tools, approval runtime, scheduler,
/// registry and ledger. Nothing here is created by the runner.
pub struct RunnerParts {
    pub provider: Arc<dyn StreamingProvider>,
    pub storage: Arc<dyn StoragePort>,
    pub security: Arc<dyn crate::domain::ports::SecurityPort>,
    /// The tools a child holds: the builtin set, without delegation.
    pub child_tools: Arc<dyn ToolSetPort>,
    pub approval: Arc<ApprovalRuntime>,
    pub scheduler: Arc<ToolScheduler>,
    pub event_bus: Arc<EventBus>,
    pub registry: Arc<NodeTree>,
    pub parent_sandbox: Arc<tokio::sync::RwLock<SandboxPolicy>>,
    pub spool: Arc<SubagentSpool>,
    pub authority: Arc<dyn AuthorityProvider>,
    pub root_authority: CapabilityToken,
    pub ledger: Arc<dyn UsageLedgerPort>,
}

/// The runner both hosts start children with, before the host's own additions.
pub fn foreground_runner(parts: RunnerParts, config: &AppConfig) -> InProcessSubagentRunner {
    InProcessSubagentRunner::new(
        parts.provider,
        parts.storage,
        parts.security,
        parts.child_tools,
        parts.approval,
        parts.scheduler,
        parts.event_bus,
        parts.registry,
        parts.parent_sandbox,
        parts.spool,
        parts.authority,
        parts.root_authority,
    )
    .with_ledger(parts.ledger)
    .with_effort_config(Arc::new(config.clone()))
}

/// Apply the operator's per-child allowances (Story 23.7): tokens, cost and time, each only
/// when configured. The flag says every child is metered: an allowance is configured, or the
/// host asked for measurement alone (`measure_always`).
pub fn with_configured_limits(
    runner: InProcessSubagentRunner,
    config: &AppConfig,
    measure_always: bool,
    daily: Option<Arc<crate::infrastructure::subagent::DailyFunding>>,
) -> (InProcessSubagentRunner, bool) {
    let budget = ChildBudgetPolicy::new(
        config.subagents.child_token_limit,
        config.subagents.child_cost_limit_micros,
        config.pricing.clone(),
    )
    .or_else(|| measure_always.then(|| ChildBudgetPolicy::measure_only(config.pricing.clone())))
    .map(|policy| policy.with_daily(daily));
    let accounted = budget.is_some();
    let runner = match budget {
        Some(policy) => runner.with_child_budget(policy),
        None => runner,
    };
    let runner = match config.subagents.child_time_limit_secs {
        Some(secs) => runner.with_child_time_limit(std::time::Duration::from_secs(secs)),
        None => runner,
    };
    (runner, accounted)
}

/// The `task` provider over `runner`, following the live configuration. `accounted` meters
/// every child against the configured allowance.
pub fn foreground_provider(
    runner: Arc<dyn crate::domain::ports::SubagentRunner>,
    registry: Arc<NodeTree>,
    agents: Arc<tokio::sync::RwLock<crate::adapters::agent_registry::AgentRegistry>>,
    models: Arc<dyn ProviderInfoPort>,
    spool: Arc<SubagentSpool>,
    config: Arc<arc_swap::ArcSwap<AppConfig>>,
    accounted: bool,
) -> SubagentProvider {
    let provider =
        SubagentProvider::new(runner, registry, agents, models, spool).with_live_failover(config);
    if accounted {
        provider.with_child_accounting()
    } else {
        provider
    }
}

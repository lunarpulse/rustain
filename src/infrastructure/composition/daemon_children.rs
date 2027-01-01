//! The daemon's local child agent (Story 26.11).
//!
//! The daemon starts a child the way the terminal does: the shared foreground runner and the
//! one `task` provider ([`super::foreground_children`]), over the daemon's own provider, tools,
//! approval runtime, ledger and node tree. What is the daemon's own is when: nothing is built
//! before the first activity, the delegation authority is admitted then (never at idle boot),
//! and every launch passes the daemon's [`DaemonLaunchGate`](crate::adapters::daemon::launch_gate).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;

use super::foreground_children::{
    ModelInfo, RunnerParts, foreground_provider, foreground_runner, with_configured_limits,
};
use crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use crate::adapters::daemon::launch_gate::DaemonLaunchGate;
use crate::adapters::daemon::runtime::{DaemonTurnRuntime, RuntimeLifecycle};
use crate::adapters::subagent::SubagentProvider;
use crate::domain::clock::Clock;
use crate::domain::models::{AgentId, AppConfig, CapabilityToken, SandboxPolicy};
use crate::domain::ports::{
    AuthorityProvider, SecurityPort, StoragePort, StreamingProvider, ToolSetPort, UsageLedgerPort,
};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::authority_ledger::AuthorityLedger;
use crate::infrastructure::runtime::event_bus::EventBus;
use crate::infrastructure::subagent::authority_trust::{
    AdmissionStatus, admit_workspace_authority,
};
use crate::infrastructure::subagent::{NodeJournal, NodeTree, SubagentSpool};

/// The authority ledger once the first activity admitted it. The daemon's node tree is built
/// at boot, before that, and revokes through this slot when a cascade kills a subtree.
pub type AuthoritySlot = Arc<OnceLock<Arc<AuthorityLedger>>>;

/// The revocation hook of the daemon's node tree: it reads the slot at the time of the kill.
pub fn revoke_hook(slot: &AuthoritySlot) -> Arc<dyn Fn(&AgentId) + Send + Sync> {
    let slot = Arc::clone(slot);
    Arc::new(move |id| {
        if let Some(ledger) = slot.get() {
            let _ = ledger.revoke_scope(id);
        }
    })
}

/// The tools a profile narrows its workers to: `[tools.config.delegation] leaf_tools = [..]`
/// (Story 26.11, replay confinement). Absent is the daemon's ordinary worker. The list only
/// narrows what the worker definition already holds; the string `"none"` gives the worker no
/// tool at all. Every other key, an empty or non-string list, any other string and a blank name
/// is an error, so a daemon never starts with a confinement it misread.
pub fn delegation_policy(
    selection: &crate::domain::models::profile::ProfileSelection,
) -> Result<DelegationPolicy, String> {
    let Some(section) = selection
        .dimensions
        .get(&crate::domain::models::PortDimension::Tools)
        .and_then(|reference| reference._config.as_ref())
        .and_then(|tools| tools.get("delegation"))
    else {
        return Ok(DelegationPolicy::default());
    };
    let bad = |why: &str| format!("[tools.config.delegation]: {why}");
    let table = section
        .as_table()
        .ok_or_else(|| bad("delegation must be a table"))?;
    if let Some(unknown) = table
        .keys()
        .find(|key| !matches!(key.as_str(), "leaf_tools" | "enabled"))
    {
        return Err(bad(&format!("unknown key {unknown}")));
    }
    let enabled = match table.get("enabled") {
        None => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| bad("enabled must be true or false"))?,
    };
    let Some(list) = table.get("leaf_tools") else {
        return Ok(DelegationPolicy {
            enabled,
            leaf_tools: None,
        });
    };
    // "none" is spelled out: an empty list stays an error, so a list that lost its names is
    // never read as a worker without tools.
    if list.as_str() == Some("none") {
        return Ok(DelegationPolicy {
            enabled,
            leaf_tools: Some(Vec::new()),
        });
    }
    let names: Vec<String> = list
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| bad("leaf_tools must be a list of tool names, or \"none\""))?;
    if names.is_empty() || names.iter().any(|name| name.trim().is_empty()) {
        return Err(bad("leaf_tools must name at least one tool, none blank"));
    }
    Ok(DelegationPolicy {
        enabled,
        leaf_tools: Some(names),
    })
}

/// What a profile says of the daemon's local worker: whether it is offered at all
/// (`enabled`, default true; `false` offers no `task` and starts nothing) and the tools it
/// holds if narrowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationPolicy {
    pub enabled: bool,
    pub leaf_tools: Option<Vec<String>>,
}

impl Default for DelegationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            leaf_tools: None,
        }
    }
}

/// What the first activity admits: the spool children write to and the authority they are
/// delegated under. `None` is a daemon whose workspace authority was refused: no child may
/// start, and the model is never offered the tool.
struct Prepared {
    spool: Arc<SubagentSpool>,
    authority: Arc<dyn AuthorityProvider>,
    root: CapabilityToken,
}

/// What the factory installed, for the steps that follow the (synchronous) build.
struct Installed {
    provider: Arc<SubagentProvider>,
    /// The tools of the workers, whose commands a stop must prove ended.
    child_tools: Arc<dyn ToolSetPort>,
    authority: Arc<dyn AuthorityProvider>,
    root: CapabilityToken,
}

/// The daemon's delegation: built at boot from handles the daemon already owns (no I/O, no
/// provider, no worker), activated at the first activity.
pub struct DaemonDelegation {
    workspace: PathBuf,
    node_tree: NodeTree,
    node_journal: Arc<NodeJournal>,
    event_bus: Arc<EventBus>,
    gate: Arc<DaemonLaunchGate>,
    authority_slot: AuthoritySlot,
    /// The profile's narrowing of the worker's tools, if it asked for one.
    leaf_tools: Option<Vec<String>>,
    prepared: tokio::sync::OnceCell<Option<Prepared>>,
    installed: OnceLock<Installed>,
}

/// What the daemon's first-activity factory passes in once its own parts exist.
pub struct InstallParts<'a> {
    pub composite: &'a CompositeToolsetAdapter,
    pub provider: Arc<dyn StreamingProvider>,
    pub models: ModelInfo,
    pub storage: Arc<dyn StoragePort>,
    pub security: Arc<dyn SecurityPort>,
    /// The tools a child holds: the builtin set, without delegation.
    pub child_tools: Arc<dyn ToolSetPort>,
    pub approval: Arc<ApprovalRuntime>,
    pub event_capacity: usize,
    pub sandbox_policy: Arc<tokio::sync::RwLock<SandboxPolicy>>,
    pub ledger: Arc<dyn UsageLedgerPort>,
    /// The daemon's daily-cap reservations, shared with its own turns.
    pub daily: Arc<crate::infrastructure::subagent::DailyFunding>,
    pub config: Arc<arc_swap::ArcSwap<AppConfig>>,
    /// The sandbox confines the commands a child starts; without it the worker has no command
    /// tool.
    pub commands_confined: bool,
}

impl DaemonDelegation {
    pub fn new(
        workspace: PathBuf,
        node_tree: NodeTree,
        node_journal: Arc<NodeJournal>,
        event_bus: Arc<EventBus>,
        gate: Arc<DaemonLaunchGate>,
        authority_slot: AuthoritySlot,
        leaf_tools: Option<Vec<String>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            node_tree,
            node_journal,
            event_bus,
            gate,
            authority_slot,
            leaf_tools,
            prepared: tokio::sync::OnceCell::new(),
            installed: OnceLock::new(),
        })
    }

    /// The gate the server binds its writer presence to.
    pub fn gate(&self) -> &Arc<DaemonLaunchGate> {
        &self.gate
    }

    async fn prepared(&self) -> Option<&Prepared> {
        self.prepared
            .get_or_init(|| async {
                let clock: Arc<dyn Clock> = Arc::new(crate::domain::clock::SystemClock::default());
                let data_dir = match crate::infrastructure::paths::data_dir() {
                    Ok(dir) => dir,
                    Err(error) => {
                        tracing::warn!(%error, "daemon delegation unavailable: no data directory");
                        return None;
                    }
                };
                let admission = admit_workspace_authority(
                    &self.workspace,
                    &data_dir,
                    self.node_journal.clone(),
                    clock,
                )
                .await;
                if let AdmissionStatus::Refused(why) = admission.status {
                    tracing::warn!("daemon delegation unavailable: {}", why.diagnostic());
                    return None;
                }
                let _ = self.authority_slot.set(admission.ledger.clone());
                let spool = match SubagentSpool::new(data_dir.join("spool")).await {
                    Ok(spool) => Arc::new(spool),
                    Err(error) => {
                        tracing::warn!(%error, "daemon delegation unavailable: no spool");
                        return None;
                    }
                };
                let authority: Arc<dyn AuthorityProvider> = Arc::new(
                    crate::adapters::authority::InProcessAuthorityProvider::new(admission.ledger)
                        .with_node_tree(Arc::new(self.node_tree.clone())),
                );
                Some(Prepared {
                    spool,
                    authority,
                    root: admission.root,
                })
            })
            .await
            .as_ref()
    }

    /// Install the `task` provider on `parts.composite`. `false`, with nothing installed, when
    /// the first activity found no admitted authority.
    pub fn install(&self, parts: InstallParts<'_>) -> bool {
        let Some(Some(prepared)) = self.prepared.get() else {
            return false;
        };
        let config = parts.config.load_full();
        let child_tools_for_stop = parts.child_tools.clone();
        let scheduler = crate::domain::services::tool_scheduler::ToolScheduler::new(
            parts.security.clone(),
            parts.child_tools.clone(),
            parts.approval.clone(),
            parts.event_capacity,
        );
        let runner = foreground_runner(
            RunnerParts {
                provider: parts.provider,
                storage: parts.storage,
                security: parts.security,
                child_tools: parts.child_tools,
                approval: parts.approval,
                scheduler,
                event_bus: self.event_bus.clone(),
                registry: Arc::new(self.node_tree.clone()),
                parent_sandbox: parts.sandbox_policy,
                spool: prepared.spool.clone(),
                authority: prepared.authority.clone(),
                root_authority: prepared.root.clone(),
                ledger: parts.ledger.clone(),
            },
            &config,
        );
        // The configured allowances apply as in the terminal. Every daemon child is metered
        // either way: it is routed through its own pinned target, so each admitted provider
        // attempt writes its own receipt to the session ledger.
        // Every attempt is also held against the daily spend cap, when one is set.
        let (runner, _) = with_configured_limits(runner, &config, true, Some(parts.daily.clone()));
        let runner: Arc<dyn crate::domain::ports::SubagentRunner> = Arc::new(runner);
        let commands_confined = parts.commands_confined;
        let provider = foreground_provider(
            runner,
            Arc::new(self.node_tree.clone()),
            // A daemon offers no named agents: the registry is empty and stays so.
            Arc::new(tokio::sync::RwLock::new(
                crate::adapters::agent_registry::AgentRegistry::new(),
            )),
            Arc::new(parts.models),
            prepared.spool.clone(),
            parts.config,
            true,
        )
        .with_launch_gate(self.gate.clone());
        let provider = if commands_confined {
            provider
        } else {
            provider.without_commands()
        };
        let provider = Arc::new(match &self.leaf_tools {
            Some(tools) => provider.with_leaf_tools(tools.clone()),
            None => provider,
        });
        parts.composite.set_subagent_provider(provider.clone());
        let _ = self.installed.set(Installed {
            provider,
            child_tools: child_tools_for_stop,
            authority: prepared.authority.clone(),
            root: prepared.root.clone(),
        });
        true
    }
}

#[async_trait]
impl RuntimeLifecycle for DaemonDelegation {
    async fn prepare(&self) {
        self.prepared().await;
    }

    async fn finish(&self, runtime: &DaemonTurnRuntime) {
        let Some(installed) = self.installed.get() else {
            return;
        };
        let Some(composite) = runtime
            .tools
            .as_any()
            .downcast_ref::<CompositeToolsetAdapter>()
        else {
            return;
        };
        installed
            .provider
            .set_authority(installed.authority.clone(), installed.root.clone())
            .await;
        composite.register_subagent_capabilities().await;
    }

    async fn settle_turn(&self) -> bool {
        self.gate.settled().await;
        let Some(installed) = self.installed.get() else {
            return true;
        };
        installed.provider.drain().await;
        // The worker's commands: every process group is ended and waited for; one that could
        // not be proved gone makes the stop an unclean one.
        installed.child_tools.settle_commands().await == 0
    }

    fn close(&self) {
        self.gate.close();
    }

    async fn shutdown(&self) -> bool {
        self.gate.close();
        self.settle_turn().await
    }
}

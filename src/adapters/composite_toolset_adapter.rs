//! Composite toolset adapter — composes builtin tools with MCP-discovered
//! tools (Story 9.1 + 9.2).
//!
//! `available_tools()` projects MCP `cached_tools` into canonical
//! `mcp__<server>__<tool>` names per ADR-06-08. `execute()` routes
//! `mcp__`-prefixed names to the appropriate `McpClientAdapter::call_tool`.
//!
//! Story 9.3a adds the `CapabilityRegistry` as an internal field (Flag 1)
//! with an `McpProvider` wrapping each `McpClientAdapter` behind the
//! `CapabilityProvider` trait.
//!
//! Story 9.3b adds `BuiltinProvider` + `SkillsProvider` registration,
//! `ToolDescriptor` domain type, full `CatalogDelta` body, and
//! `emit_catalog_delta` Phase A no-op.

use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Global counter for synthetic tool_use_id generation in the composite adapter.
static COMPOSITE_TOOL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Upper bound on reaping one MCP child during session teardown. A hung child
/// shutdown must not stall `close_session` with a non-terminal registered node.
const MCP_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

use crate::domain::errors::{ToolError, TransitionError};
use crate::domain::events::{AppEvent, ToolProgressEvent};
use crate::domain::models::{
    CheckpointId, HealthSummary, McpConnectionState, McpHealthRow, McpServerSpec, ToolDefinition,
    ToolResult, TransitionState, capability_registry::CapabilityRegistry,
    capability_registry::RegisterHandle, capability_registry::RegistryError,
};
use crate::domain::ports::CapabilityProvider;
use crate::domain::ports::ToolSetPort;
use crate::domain::services::swap_tier::SwapTier;

/// Composes a builtin `ToolSetAdapter` with zero or more `McpClientAdapter`s.
pub struct CompositeToolsetAdapter {
    builtin: Arc<dyn ToolSetPort>,
    mcp_clients: Vec<Arc<crate::adapters::mcp::client::McpClientAdapter>>,
    server_specs: Vec<McpServerSpec>,
    include_builtin: bool,
    /// Story 9.3a — internal registry of all capabilities (Flag 1).
    /// Stored as `Arc` so `RegisterHandle` Weak refs remain valid across
    /// repopulations (fixes review finding: temporary Arc invalidated Weak refs).
    capability_registry: Arc<CapabilityRegistry>,
    /// Handles keeping discovered capabilities alive.
    subscription_handles: TokioMutex<Vec<RegisterHandle>>,
    /// 18.9b-a review patch — handles from the a2a eager-registration spawn
    /// (`set_a2a_provider`) live in their own never-replaced slot:
    /// `populate_registry` *replaces* `subscription_handles`, and a dropped
    /// `RegisterHandle` async-deregisters its capability, so a shared vec let
    /// a populate race erase freshly-registered a2a capabilities.
    a2a_subscription_handles: Arc<TokioMutex<Vec<RegisterHandle>>>,
    /// Supervisor-owned connect + reconnect tasks. `Arc` so the spawned lazy
    /// connector can retain its reconnect handles here too; session teardown
    /// aborts and awaits every retained handle. Tokio mutex keeps the std
    /// ratchet at 4.
    mcp_connection_tasks: Arc<TokioMutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Set true (under the task lock) by `stop_mcp_connections` so a `start`
    /// racing teardown aborts its freshly-spawned task instead of leaking it.
    mcp_closed: Arc<std::sync::atomic::AtomicBool>,
    /// Story C-3 (AD-4) — `true` once the initial connect attempt of every MCP
    /// server has finished, or there is nothing to connect. The daemon's turn
    /// task waits on it (bounded) before reading the tool catalogue; the TUI
    /// never does.
    mcp_settled: Arc<tokio::sync::watch::Sender<bool>>,
    /// Story 9.3b — optional skill activator for `SkillsProvider` registration.
    skill_activator: Option<Arc<crate::adapters::skill_activation::SkillActivator>>,
    /// Story 10.3b — previous catalog snapshot for delta computation.
    prev_catalog: TokioMutex<Vec<crate::domain::models::tool_descriptor::ToolDescriptor>>,
    /// Story 9.3b — monotonic version counter for catalog deltas.
    catalog_version: AtomicU64,
    /// Story 9.7 Phase B — broadcast sender for catalog deltas.
    /// When `Some`, `emit_catalog_delta` sends the delta after computing it.
    /// Set by `set_catalog_broadcast` after `CatalogObserverRegistry` is
    /// constructed (two-phase wiring: adapter built first, then registry).
    #[cfg(feature = "meta-search")]
    catalog_broadcast:
        std::sync::OnceLock<tokio::sync::broadcast::Sender<crate::domain::models::CatalogDelta>>,
    /// Story 10.0 — optional subagent provider for agent dispatch.
    /// Uses OnceLock for two-phase wiring (adapter built first, then provider).
    subagent_provider: std::sync::OnceLock<Arc<crate::adapters::subagent::SubagentProvider>>,
    /// Story 17.4a — cached AgentCard inventory provider, injected after startup composition.
    #[cfg(feature = "a2a")]
    a2a_provider: std::sync::OnceLock<Arc<crate::adapters::a2a::provider::A2aProvider>>,
    /// Standalone proposal tool, deliberately outside capability discovery.
    #[cfg(feature = "a2a")]
    team_proposal_tool:
        std::sync::OnceLock<Arc<crate::adapters::a2a::team_proposal_tool::TeamProposalTool>>,
    /// Story 26.3 — the paired-conversation tool. Empty in every composition until a
    /// sender is bound (slice 6): while empty it is absent from the catalogue and a
    /// call to it is refused as an unknown tool.
    conversation_tool: std::sync::OnceLock<Arc<crate::adapters::rap::ConversationTool>>,
    room_tool: std::sync::OnceLock<Arc<crate::adapters::shared_room::RoomTool>>,
    work_tool: std::sync::OnceLock<Arc<crate::adapters::shared_room::WorkTool>>,
}

/// What a turn's host lets one `tool` call do about background work (Story 27.2): the owner
/// facts the provider needs, or the origin a blocking child of counted work carries, or an
/// error when the call asks for what the host does not allow. A turn whose context holds
/// foreign material starts no background work, runs a blocking `task` as in any turn without
/// owner facts, and still lets its owner read the output of its own tasks.
fn call_scope<'a>(
    host: Option<&'a crate::domain::ports::BackgroundHost>,
    tool: &str,
    wants_background: bool,
) -> Result<
    (
        Option<&'a crate::domain::ports::OwnedCall>,
        Option<&'a crate::domain::ports::WorkOrigin>,
    ),
    ToolError,
> {
    use crate::domain::ports::BackgroundHost;
    let unavailable = |reason: &str| {
        ToolError::ExecutionFailed(format!("background tasks are not available here: {reason}"))
    };
    match host {
        Some(BackgroundHost::Owned(call)) => Ok((Some(call), None)),
        Some(BackgroundHost::Counted(origin)) if !wants_background => Ok((None, Some(origin))),
        Some(BackgroundHost::Counted(_)) => Err(unavailable("a child of owned work starts none")),
        Some(BackgroundHost::ReadOnly { reason, .. }) if wants_background => {
            Err(unavailable(reason))
        }
        Some(BackgroundHost::ReadOnly { call, .. }) if tool == "read_task_output" => {
            Ok((Some(call), None))
        }
        Some(BackgroundHost::ReadOnly { .. }) => Ok((None, None)),
        Some(BackgroundHost::Refused(reason)) if wants_background => Err(unavailable(reason)),
        Some(BackgroundHost::Refused(_)) | None => Ok((None, None)),
    }
}

/// The trusted, per-call context `invoke_subagent` forwards (Story Q-6 AC3).
/// Borrowed from the call's own [`ToolInvocation`](crate::domain::models::ToolInvocation);
/// [`Self::NONE`] is a call that has none — it never falls back to another call's.
#[derive(Clone, Copy)]
struct SubagentCallContext<'a> {
    conversation_id: &'a str,
    parent_ctx_tokens: u32,
    parent_trace: Option<&'a crate::domain::models::TraceContext>,
    parent_effort: crate::domain::models::reasoning::Reasoning,
    /// The call's scheduler route. A trusted interactive `task` call may open a Session Visit
    /// capture (candidate, default off); a host's launch gate judges every launch by it.
    route: Option<crate::domain::models::turn::TurnRoute>,
    /// What the host of this call's turn says about background work; `None` is a call no
    /// host described, never another call's.
    background: Option<&'a crate::domain::ports::BackgroundHost>,
}

/// The refusal text of a launch a host's gate stopped.
fn launch_error(content: String) -> ToolResult {
    ToolResult {
        tool_use_id: String::new(),
        content,
        is_error: true,
        images: Vec::new(),
    }
}

/// A gated host launches one plain foreground worker: a description and a prompt. Any other
/// option (a named agent, a resumed or background task, a model hint, an isolation request)
/// is refused in words, never dropped or replaced by something else.
fn unsupported_launch_options(tool: &str, input: &serde_json::Value) -> Option<String> {
    if tool != "task" {
        return Some(format!(
            "Subagent launch refused: '{tool}' is not available here. Only a plain foreground task is."
        ));
    }
    let object = input.as_object()?;
    let mut extra: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !matches!(*key, "description" | "prompt"))
        .collect();
    if extra.is_empty() {
        // Both are literal, non-blank text: a blank or mistyped one starts nothing.
        let wrong: Vec<&str> = ["description", "prompt"]
            .into_iter()
            .filter(|key| {
                object
                    .get(*key)
                    .is_some_and(|value| value.as_str().is_none_or(|text| text.trim().is_empty()))
            })
            .collect();
        if wrong.is_empty() {
            return None;
        }
        return Some(format!(
            "Subagent launch refused: {} must be non-empty text. Nothing was started.",
            wrong.join(" and ")
        ));
    }
    extra.sort_unstable();
    Some(format!(
        "Subagent launch refused: this host runs a plain foreground task only (a description and a prompt); unsupported option(s): {}. Nothing was started.",
        extra.join(", ")
    ))
}

impl SubagentCallContext<'_> {
    const NONE: SubagentCallContext<'static> = SubagentCallContext {
        conversation_id: "",
        parent_ctx_tokens: 0,
        parent_trace: None,
        parent_effort: crate::domain::models::reasoning::Reasoning::ModelDefault,
        route: None,
        background: None,
    };
}

impl CompositeToolsetAdapter {
    pub fn new(
        builtin: Arc<dyn ToolSetPort>,
        mcp_clients: Vec<Arc<crate::adapters::mcp::client::McpClientAdapter>>,
        server_specs: Vec<McpServerSpec>,
        include_builtin: bool,
        event_tx: Option<mpsc::UnboundedSender<AppEvent>>,
        skill_activator: Option<Arc<crate::adapters::skill_activation::SkillActivator>>,
        subagent_provider: Option<Arc<crate::adapters::subagent::SubagentProvider>>,
    ) -> Self {
        let capability_registry = Arc::new(CapabilityRegistry::new(event_tx));
        // P-15: Validate no duplicate server IDs
        let mut seen = std::collections::HashSet::new();
        for client in &mcp_clients {
            let id = client.server_id();
            if !seen.insert(id) {
                tracing::error!(server_id = %id, "Duplicate MCP server ID detected — routing will be nondeterministic");
            }
        }
        let subagent_provider_cell = std::sync::OnceLock::new();
        if let Some(p) = subagent_provider {
            let _ = subagent_provider_cell.set(p);
        }
        let mcp_clients_empty = mcp_clients.is_empty();
        Self {
            builtin,
            mcp_clients,
            server_specs,
            include_builtin,
            capability_registry,
            subscription_handles: TokioMutex::new(Vec::new()),
            a2a_subscription_handles: Arc::new(TokioMutex::new(Vec::new())),
            mcp_connection_tasks: Arc::new(TokioMutex::new(Vec::new())),
            mcp_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_settled: Arc::new(tokio::sync::watch::channel(mcp_clients_empty).0),
            skill_activator,
            prev_catalog: TokioMutex::new(Vec::new()),
            catalog_version: AtomicU64::new(0),
            #[cfg(feature = "meta-search")]
            catalog_broadcast: std::sync::OnceLock::new(),
            subagent_provider: subagent_provider_cell,
            #[cfg(feature = "a2a")]
            a2a_provider: std::sync::OnceLock::new(),
            #[cfg(feature = "a2a")]
            team_proposal_tool: std::sync::OnceLock::new(),
            conversation_tool: std::sync::OnceLock::new(),
            room_tool: std::sync::OnceLock::new(),
            work_tool: std::sync::OnceLock::new(),
        }
    }

    /// Install the paired-conversation tool (Story 26.3). Single-shot; nothing in the
    /// default composition calls it, so by default the model never sees the tool.
    pub fn set_conversation_tool(&self, tool: Arc<crate::adapters::rap::ConversationTool>) -> bool {
        self.conversation_tool.set(tool).is_ok()
    }

    /// The room host the room tool is bound to, if any (Story 28.6: the request boundary).
    #[must_use]
    pub fn room_host(&self) -> Option<Arc<crate::adapters::shared_room::RoomHost>> {
        self.room_tool.get().and_then(|tool| tool.host())
    }

    /// Advertise and serve `room_say` (Story 28.2). Once.
    pub fn set_room_tool(&self, tool: Arc<crate::adapters::shared_room::RoomTool>) -> bool {
        self.room_tool.set(tool).is_ok()
    }

    /// Install the room's work tool (Story 28.3). Once; until then it is not offered.
    pub fn set_work_tool(&self, tool: Arc<crate::adapters::shared_room::WorkTool>) -> bool {
        self.work_tool.set(tool).is_ok()
    }

    /// The subagent provider and capability id when `tool_name` names a
    /// registered subagent capability.
    fn subagent_target(
        &self,
        tool_name: &str,
    ) -> Option<(
        Arc<crate::adapters::subagent::SubagentProvider>,
        crate::domain::models::CapabilityId,
    )> {
        let provider = self.subagent_provider.get()?;
        self.capability_registry
            .snapshot()
            .into_iter()
            .find(|cap| cap.protocol == "subagent" && cap.name == tool_name)
            .map(|cap| (provider.clone(), cap.id))
    }

    /// Dispatch a subagent capability. Every internal key the provider reads is
    /// written HERE from the call's own trusted context (`ctx`), always — `null`/
    /// zero when the call has none — so a value the model put in the tool
    /// arguments, or a previous call's context, can never reach the provider
    /// (Story Q-6 AC3; the two restriction rail keys follow the same rule).
    async fn invoke_subagent(
        &self,
        provider: &crate::adapters::subagent::SubagentProvider,
        capability_id: &crate::domain::models::CapabilityId,
        mut input: serde_json::Value,
        cancel: CancellationToken,
        agent_restriction: Option<&crate::domain::models::AgentToolRestriction>,
        skill_restriction: Option<&crate::domain::models::SkillToolRestriction>,
        ctx: SubagentCallContext<'_>,
    ) -> Result<ToolResult, ToolError> {
        // Story 26.11: a host that gates launches offers only the plain foreground `task`, and
        // its gate decides before anything is resolved, reserved or started. Both checks read
        // the call's own facts, never the model's input.
        let gated = provider
            .launch_gate()
            .filter(|_| capability_id.tool != "read_task_output")
            .cloned();
        let call = crate::domain::ports::CALL_CONTEXT
            .try_with(|call| *call)
            .unwrap_or_default();
        let facts = crate::domain::ports::LaunchFacts {
            route: ctx.route,
            conversation_id: ctx.conversation_id.to_owned(),
            lease: call.lease,
            tainted: call.tainted,
        };
        if let Some(gate) = &gated {
            if let Some(refusal) = unsupported_launch_options(&capability_id.tool, &input) {
                return Ok(launch_error(refusal));
            }
            if let Err(refusal) = gate
                .admit(&facts, crate::domain::ports::LaunchStage::Call)
                .await
            {
                return Ok(launch_error(refusal.0));
            }
        }
        crate::domain::models::DelegationRestrictions::write_to_rail(
            &mut input,
            agent_restriction,
            skill_restriction,
        );
        if let Some(obj) = input.as_object_mut() {
            obj.insert(
                "__parent_ctx_tokens".into(),
                serde_json::json!(ctx.parent_ctx_tokens),
            );
            obj.insert("__parent_trace".into(), serde_json::json!(ctx.parent_trace));
            // Story 22.5: written here, from the call's own context, on every subagent call.
            obj.insert(
                "__parent_effort".into(),
                serde_json::json!(ctx.parent_effort.as_str()),
            );
            obj.insert(
                "__conversation_id".into(),
                serde_json::json!(ctx.conversation_id),
            );
        }
        // A trusted interactive `task` call may open a Session Visit capture: the one entry
        // checks it with the call's owner facts, together with every other task path.
        #[cfg(feature = "session-visit")]
        let visit_root = (capability_id.tool == "task"
            && ctx.route == Some(crate::domain::models::turn::TurnRoute::Interactive)
            && !ctx.conversation_id.is_empty())
        .then_some(ctx.conversation_id);
        #[cfg(not(feature = "session-visit"))]
        let visit_root: Option<&str> = None;
        let wants_background =
            input.get("background").and_then(serde_json::Value::as_bool) == Some(true);
        let (call, counted) = call_scope(ctx.background, &capability_id.tool, wants_background)?;
        let invocation = provider.invoke_scoped(capability_id, input, cancel, call, visit_root);
        let invocation = async {
            match gated {
                Some(_) => {
                    crate::domain::ports::LAUNCH_FACTS
                        .scope(facts, invocation)
                        .await
                }
                None => invocation.await,
            }
        };
        // The counted origin is carried into this one future, never inherited by a task.
        let result = match counted {
            Some(origin) => {
                crate::domain::ports::LAUNCH_ORIGIN
                    .scope(origin.clone(), invocation)
                    .await
            }
            None => invocation.await,
        };
        result.map_err(|e| ToolError::ExecutionFailed(e.to_string()))
    }

    /// Story 9.3a — access the capability registry.
    pub fn capability_registry(&self) -> &Arc<CapabilityRegistry> {
        &self.capability_registry
    }

    pub fn subagent_provider(&self) -> Option<&Arc<crate::adapters::subagent::SubagentProvider>> {
        self.subagent_provider.get()
    }

    /// Story 9.7 Phase B — wire the catalog delta broadcast sender.
    /// Called after `CatalogObserverRegistry` is constructed.
    #[cfg(feature = "meta-search")]
    pub fn set_catalog_broadcast(
        &self,
        sender: tokio::sync::broadcast::Sender<crate::domain::models::CatalogDelta>,
    ) {
        let _ = self.catalog_broadcast.set(sender);
    }

    /// Story 10.2 — wire the subagent provider after composition.
    /// Called after `SubagentProvider` is constructed in startup.rs.
    pub fn set_subagent_provider(
        &self,
        provider: Arc<crate::adapters::subagent::SubagentProvider>,
    ) {
        let _ = self.subagent_provider.set(provider);
    }

    /// Story 26.11 — publish the subagent provider's capabilities (`task`,
    /// `read_task_output`) to the registry without the rest of a full discovery. A host that
    /// installs the provider after its composite exists (the daemon) calls this once.
    pub async fn register_subagent_capabilities(&self) {
        let Some(provider) = self.subagent_provider.get() else {
            return;
        };
        match self
            .capability_registry
            .discover_and_register_all(provider.as_ref(), "subagent")
            .await
        {
            // The never-replaced slot: a later `populate_registry` swaps its own list, and a
            // dropped handle would deregister what it registered.
            Ok(handles) => self.a2a_subscription_handles.lock().await.extend(handles),
            Err(error) => tracing::warn!(%error, "subagent capability registration failed"),
        }
    }

    /// Story 17.4a — wire the discovery-only A2A provider after composition.
    #[cfg(feature = "a2a")]
    pub fn set_a2a_provider(&self, provider: Arc<crate::adapters::a2a::provider::A2aProvider>) {
        if self.a2a_provider.set(provider.clone()).is_err() {
            return;
        }
        let registry = Arc::clone(&self.capability_registry);
        let subscription_handles = Arc::clone(&self.a2a_subscription_handles);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                match registry
                    .discover_and_register_all(provider.as_ref(), "a2a")
                    .await
                {
                    Ok(handles) => subscription_handles.lock().await.extend(handles),
                    Err(error) => {
                        tracing::warn!(%error, "A2A capability registry population failed")
                    }
                }
            });
        } else {
            tracing::warn!("A2A capability registry population requires an async runtime");
        }
    }
    /// Install the operator-reviewed proposal capability without adding it to
    /// the shared capability registry or domain catalog.
    #[cfg(feature = "a2a")]
    pub(crate) fn set_team_proposal_tool(
        &self,
        tool: Arc<crate::adapters::a2a::team_proposal_tool::TeamProposalTool>,
    ) {
        let _ = self.team_proposal_tool.set(tool);
    }

    /// Story 9.3b — read the current catalog version (for tests).
    pub fn catalog_version(&self) -> u64 {
        self.catalog_version.load(Ordering::Relaxed)
    }

    /// Discover and register all capabilities into the registry.
    ///
    /// Called post-construction from startup or after MCP catalog changes.
    /// Idempotent — re-registration of the same id emits
    /// `CapabilityEvent::Updated`, not duplicates.
    ///
    /// Story 9.3b: registers builtin → skills → MCP, then emits catalog delta.
    pub async fn populate_registry(&self) -> Result<(), RegistryError> {
        let mut handles = Vec::new();
        let mut errors: Vec<String> = Vec::new();

        // 1. Builtin (when enabled per Story 9.2 AC-8 [tools.config].include_builtin)
        if self.include_builtin {
            let provider = crate::adapters::builtin::BuiltinProvider::new(self.builtin.clone());
            match self
                .capability_registry
                .discover_and_register_all(&provider, "builtin")
                .await
            {
                Ok(h) => handles.extend(h),
                Err(e) => errors.push(format!("builtin: {e}")),
            }
        }

        // 2. Skills (always — `[skills].disabled` is honored inside SkillRegistry::discover)
        if let Some(skill_activator) = self.skill_activator.as_ref() {
            let provider =
                crate::adapters::skill_provider::SkillsProvider::new(skill_activator.clone());
            match self
                .capability_registry
                .discover_and_register_all(&provider, "skill")
                .await
            {
                Ok(h) => handles.extend(h),
                Err(e) => errors.push(format!("skill: {e}")),
            }
        }

        // 3. MCP (existing 9.3a logic, unchanged structure)
        for client in &self.mcp_clients {
            let provider = crate::adapters::mcp::mcp_provider::McpProvider::new(client.clone());
            let provider_id = format!("mcp:{}", client.server_id());
            match self
                .capability_registry
                .discover_and_register_all(&provider, &provider_id)
                .await
            {
                Ok(h) => handles.extend(h),
                Err(e) => errors.push(format!("mcp:{provider_id}: {e}")),
            }
        }

        // 4. Subagent (Story 10.0 + 10.2)
        if let Some(subagent_provider) = self.subagent_provider.get() {
            match self
                .capability_registry
                .discover_and_register_all(subagent_provider.as_ref(), "subagent")
                .await
            {
                Ok(h) => handles.extend(h),
                Err(e) => errors.push(format!("subagent: {e}")),
            }
        }

        // 5. A2A AgentCard inventory (Story 17.4a; discovery only).
        #[cfg(feature = "a2a")]
        if let Some(a2a_provider) = self.a2a_provider.get() {
            match self
                .capability_registry
                .discover_and_register_all(a2a_provider.as_ref(), "a2a")
                .await
            {
                Ok(h) => handles.extend(h),
                Err(e) => errors.push(format!("a2a: {e}")),
            }
        }

        // Replace stored handles
        {
            let mut guard = self.subscription_handles.lock().await;
            *guard = handles;
        }

        // Story 9.3b AC-6 — emit delta after all providers registered
        self.emit_catalog_delta().await?;

        if !errors.is_empty() {
            let msg = errors.join("; ");
            tracing::warn!(%msg, "populate_registry partial failures");
            return Err(RegistryError::DiscoverFailed(
                crate::domain::models::capability::CapabilityError::Discover(msg),
            ));
        }

        Ok(())
    }

    /// Story 9.3b AC-9-3b-6 RELAXED Phase A — compute and emit catalog delta.
    ///
    /// Phase A: internal computation only. The delta is computed against
    /// `self.prev_catalog`, the version counter increments, and the new
    /// snapshot replaces `prev_catalog` — but the result is NOT broadcast.
    /// Returns `Ok(())` always.
    ///
    /// Phase B (Story 9.7 — DEFERRED): the broadcast sender + owned-task
    /// debounce wiring lands. The method body changes; the signature
    /// stays stable.
    pub async fn emit_catalog_delta(&self) -> Result<(), RegistryError> {
        let snapshot: Vec<crate::domain::models::tool_descriptor::ToolDescriptor> = self
            .capability_registry
            .snapshot()
            .iter()
            .map(crate::domain::models::tool_descriptor::ToolDescriptor::from)
            .collect();
        let version = self.catalog_version.fetch_add(1, Ordering::Relaxed) + 1;

        let prev_ids: std::collections::BTreeSet<crate::domain::models::tool_descriptor::ToolId> = {
            let prev = self.prev_catalog.lock().await;
            prev.iter().map(|t| t.id.clone()).collect()
        };
        let new_ids: std::collections::BTreeSet<crate::domain::models::tool_descriptor::ToolId> =
            snapshot.iter().map(|t| t.id.clone()).collect();

        let added: Vec<crate::domain::models::tool_descriptor::ToolDescriptor> = snapshot
            .iter()
            .filter(|t| !prev_ids.contains(&t.id))
            .cloned()
            .collect();
        let removed: Vec<crate::domain::models::tool_descriptor::ToolId> =
            prev_ids.difference(&new_ids).cloned().collect();

        let delta = crate::domain::models::CatalogDelta {
            added,
            removed,
            version,
        };
        // Update prev_catalog AFTER computing the delta
        {
            let mut prev = self.prev_catalog.lock().await;
            *prev = snapshot;
        }

        // PHASE B: broadcast to observers if sender wired.
        #[cfg(feature = "meta-search")]
        if let Some(sender) = self.catalog_broadcast.get() {
            let _ = sender.send(delta.clone());
        }

        tracing::debug!(
            added = delta.added.len(),
            removed = delta.removed.len(),
            version = delta.version,
            "catalog delta computed"
        );

        Ok(())
    }

    pub fn mcp_clients(&self) -> &[Arc<crate::adapters::mcp::client::McpClientAdapter>] {
        &self.mcp_clients
    }

    pub fn mcp_server_specs(&self) -> &[McpServerSpec] {
        &self.server_specs
    }

    pub fn connected_servers(&self) -> Vec<&str> {
        self.mcp_clients
            .iter()
            .filter(|c| matches!(c.state(), McpConnectionState::Connected { .. }))
            .map(|c| c.server_id())
            .collect()
    }

    pub fn mcp_health_rows(&self) -> Vec<McpHealthRow> {
        self.mcp_clients
            .iter()
            .map(|c| {
                let state = c.state();
                McpHealthRow {
                    server_name: c.server_id().to_string(),
                    transport: format!(
                        "{:?}",
                        self.server_specs
                            .iter()
                            .find(|s| s.id == c.server_id())
                            .map(|s| s.transport)
                            .unwrap_or(crate::domain::models::McpTransport::Stdio)
                    )
                    .to_lowercase(),
                    level: state.health_level(),
                    metric: state.metric(),
                }
            })
            .collect()
    }

    /// Ids of every configured MCP server, sorted (daemon announce / settle log).
    pub fn mcp_server_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .mcp_clients
            .iter()
            .map(|c| c.server_id().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// Story C-3 (AD-4) — whether the initial connect attempt of every MCP
    /// server has finished (success or failure). `true` when there are no MCP
    /// clients, or when `start_mcp_connections` was skipped
    /// ([`mark_mcp_settled`](Self::mark_mcp_settled)).
    pub fn is_mcp_settled(&self) -> bool {
        *self.mcp_settled.borrow()
    }

    /// Mark the composite settled without connecting (admission closed, or the
    /// supervisors were aborted): nothing will ever settle it otherwise.
    pub fn mark_mcp_settled(&self) {
        self.mcp_settled.send_replace(true);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn has_mcp_connection_supervisors(&self) -> bool {
        !self
            .mcp_connection_tasks
            .try_lock()
            .is_ok_and(|tasks| tasks.is_empty())
    }

    /// Wait up to `bound` for the initial connect attempts to finish. `true`
    /// when settled, `false` when the bound elapsed first.
    pub async fn mcp_initial_connect_settled(&self, bound: std::time::Duration) -> bool {
        let mut rx = self.mcp_settled.subscribe();
        matches!(
            tokio::time::timeout(bound, rx.wait_for(|settled| *settled)).await,
            Ok(Ok(_))
        )
    }

    pub fn start_mcp_connections(&self) {
        if self.mcp_clients.is_empty() {
            return;
        }
        let clients = self.mcp_clients.clone();
        let sink = Arc::clone(&self.mcp_connection_tasks);
        let closed = Arc::clone(&self.mcp_closed);
        let settled = Arc::clone(&self.mcp_settled);
        let handle = tokio::spawn(async move {
            crate::adapters::mcp::lazy_connect::lazy_connect_all(clients, sink, closed).await;
            settled.send_replace(true);
        });
        // Register under the SAME lock that stop() drains. If the session
        // already closed (or is draining), abort instead of leaking the task
        // past teardown — closing the start/stop race.
        match self.mcp_connection_tasks.try_lock() {
            Ok(mut tasks) => {
                if self.mcp_closed.load(std::sync::atomic::Ordering::SeqCst) {
                    handle.abort();
                    self.mark_mcp_settled();
                } else {
                    tasks.push(handle);
                }
            }
            Err(_) => {
                handle.abort();
                self.mark_mcp_settled();
                tracing::warn!("MCP connection supervisor busy; aborted duplicate start task");
            }
        }
    }

    /// Abort supervisors after clients have fenced and signalled their transports.
    pub async fn abort_mcp_supervisors(&self) {
        let tasks = {
            let mut tasks = self.mcp_connection_tasks.lock().await;
            // Mark closed FIRST, under the lock, so a concurrent start() aborts
            // its freshly-spawned task rather than pushing it past this drain.
            self.mcp_closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::mem::take(&mut *tasks)
        };
        // Aborts both the connect task AND any retained reconnect tasks, so a
        // reconnect can no longer spawn a child after session close.
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        self.mark_mcp_settled();
    }

    /// Fence all clients, disconnect concurrently within `bound`, then reap
    /// all registered attempts under a shared one-second bound. Returns counts
    /// of already-gone clients and clients killed by the final reap; failures
    /// are logged separately and never counted as killed.
    pub async fn shutdown_mcp_clients(&self, bound: std::time::Duration) -> (usize, usize) {
        for client in &self.mcp_clients {
            client.begin_shutdown();
        }
        self.mcp_closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let results = futures::future::join_all(self.mcp_clients.iter().map(|client| async move {
            match tokio::time::timeout(bound, client.disconnect()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(server = %client.server_id(), %error, "MCP disconnect failed during daemon shutdown");
                    client.signal_shutdown();
                }
                Err(_) => {
                    tracing::warn!(server = %client.server_id(), "MCP disconnect did not finish within the bound; force-stopping the child");
                    client.signal_shutdown();
                }
            }
            client.begin_shutdown();
            let reap = client
                .force_stop_children(std::time::Duration::from_secs(1))
                .await;
            match reap {
                crate::adapters::mcp::client::ChildReap::Stuck => {
                    tracing::error!(server = %client.server_id(), "MCP child did not exit within the shared shutdown bound after SIGKILL");
                }
                crate::adapters::mcp::client::ChildReap::Unstopped => {
                    tracing::error!(server = %client.server_id(), "MCP child could NOT be stopped (no pidfd or a failed syscall); it may outlive the daemon. PID-file removal proceeds best-effort");
                }
                _ => {}
            }
            reap
        }))
        .await;
        let closed = results
            .iter()
            .filter(|result| **result == crate::adapters::mcp::client::ChildReap::Gone)
            .count();
        let killed = results
            .iter()
            .filter(|result| **result == crate::adapters::mcp::client::ChildReap::Killed)
            .count();
        (closed, killed)
    }

    /// Cooperative cancel-then-reap for one session's MCP children. Idempotent:
    /// drained connect/reconnect handles and disconnected clients make a second
    /// call a no-op. Each child reap is time-bounded so a hung MCP shutdown
    /// cannot stall session teardown.
    pub async fn stop_mcp_connections(&self) {
        let _ = self.shutdown_mcp_clients(MCP_REAP_TIMEOUT).await;
        self.abort_mcp_supervisors().await;
    }

    async fn dispatch_mcp_call(
        &self,
        client: std::sync::Arc<crate::adapters::mcp::client::McpClientAdapter>,
        tool_name: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        tool_use_id: String,
        _progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
    ) -> Result<ToolResult, ToolError> {
        // P-22: progress_tx is accepted but MCP tools don't support progress events yet
        // TODO: Wire progress channel when rmcp supports streaming results
        match client.call_tool(tool_name, input, cancel).await {
            Ok(mut result) => {
                result.tool_use_id = tool_use_id;
                tracing::debug!(
                    server = %client.server_id(),
                    "MCP tool call completed"
                );
                Ok(result)
            }
            Err(e) => {
                tracing::warn!(
                    server = %client.server_id(),
                    error = %e,
                    "MCP tool call failed"
                );
                Err(match &e {
                    crate::adapters::mcp::error::McpError::Cancelled => ToolError::Cancelled,
                    crate::adapters::mcp::error::McpError::Timeout(_) => ToolError::Timeout,
                    _ => ToolError::ExecutionFailed(e.to_string()),
                })
            }
        }
    }
}

#[async_trait]
impl ToolSetPort for CompositeToolsetAdapter {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        let mut out = if self.include_builtin {
            self.builtin.available_tools()
        } else {
            Vec::new()
        };

        for client in &self.mcp_clients {
            let state = client.state();
            if !matches!(
                state,
                McpConnectionState::Connected { .. } | McpConnectionState::Degraded { .. }
            ) {
                continue;
            }
            if let Some(tools) = client.cached_tools() {
                let server_id = client.server_id();
                for tool in &tools {
                    if let Some(projected) =
                        crate::adapters::mcp::tool_projection::project_tool(server_id, tool)
                    {
                        out.push(projected);
                    }
                }
            }
        }
        #[cfg(feature = "a2a")]
        if self.team_proposal_tool.get().is_some() {
            out.push(crate::adapters::a2a::team_proposal_tool::TeamProposalTool::definition());
        }
        if self.conversation_tool.get().is_some() {
            out.push(crate::adapters::rap::ConversationTool::definition());
        }
        if self.room_tool.get().is_some_and(|tool| tool.offered()) {
            out.push(crate::adapters::shared_room::RoomTool::definition());
        }
        if self.work_tool.get().is_some_and(|tool| tool.offered()) {
            out.push(crate::adapters::shared_room::WorkTool::definition());
        }

        // Story 10.7 — include subagent capabilities from the registry snapshot.
        // The registry holds capabilities discovered from all providers; subagent
        // tools (task, read_task_output) are advertised via SubagentProvider::discover().
        for cap in self.capability_registry.snapshot() {
            if cap.protocol == "subagent" {
                out.push(ToolDefinition {
                    name: cap.name.clone(),
                    description: cap.description.clone(),
                    input_schema: cap.input_schema.clone(),
                    parallel_safe: cap.parallel_safe,
                });
            }
        }
        // Story 17.4b (R-D) — expose A2A peer skills under the namespaced wire
        // name `a2a__<peer>__<skill>`, built from the CapabilityId, NEVER the raw
        // peer-chosen `cap.name` (a hostile peer naming its skill `Read` must not
        // reach the LLM surface as `Read`). The `a2a__` prefix also guarantees
        // `risk_for_tool`'s fail-safe arm fires.
        for cap in self.capability_registry.snapshot() {
            if cap.protocol == "a2a"
                && let Some(wire_name) = cap.id.to_a2a_wire_name()
            {
                out.push(ToolDefinition {
                    name: wire_name,
                    description: cap.description.clone(),
                    input_schema: cap.input_schema.clone(),
                    parallel_safe: cap.parallel_safe,
                });
            }
        }

        out
    }

    /// Story 9.3b — domain catalog shape from the internal registry.
    fn describe(&self) -> Vec<crate::domain::models::tool_descriptor::ToolDescriptor> {
        self.capability_registry
            .snapshot()
            .iter()
            .map(crate::domain::models::tool_descriptor::ToolDescriptor::from)
            .collect()
    }

    fn health_snapshot(&self) -> HealthSummary {
        let builtin_health = self.builtin.health_snapshot();

        if self.mcp_clients.is_empty() {
            return builtin_health;
        }

        // Worst level among all MCP clients
        let mcp_levels: Vec<_> = self
            .mcp_clients
            .iter()
            .map(|c| c.state().health_level())
            .collect();

        let worst_mcp_level = mcp_levels
            .iter()
            .max_by_key(|l| match l {
                crate::domain::models::HealthLevel::Error => 3,
                crate::domain::models::HealthLevel::Degraded => 2,
                crate::domain::models::HealthLevel::Healthy => 1,
                crate::domain::models::HealthLevel::Unknown => 0,
            })
            .copied()
            .unwrap_or(crate::domain::models::HealthLevel::Unknown);

        let connected_count = self
            .mcp_clients
            .iter()
            .filter(|c| matches!(c.state(), McpConnectionState::Connected { .. }))
            .count();

        let total_mcp_tools: usize = self
            .mcp_clients
            .iter()
            .filter_map(|c| match c.state() {
                McpConnectionState::Connected { tool_count, .. } => Some(tool_count),
                _ => None,
            })
            .sum();

        let builtin_tool_count = self.builtin.available_tools().len();
        let metric = format!(
            "tools: {builtin_tool_count} builtin + {total_mcp_tools} mcp ({connected_count}/{} connected)",
            self.mcp_clients.len()
        );

        let overall_level = match (builtin_health.level, worst_mcp_level) {
            (crate::domain::models::HealthLevel::Error, _)
            | (_, crate::domain::models::HealthLevel::Error) => {
                crate::domain::models::HealthLevel::Error
            }
            (crate::domain::models::HealthLevel::Degraded, _)
            | (_, crate::domain::models::HealthLevel::Degraded) => {
                crate::domain::models::HealthLevel::Degraded
            }
            (
                crate::domain::models::HealthLevel::Healthy,
                crate::domain::models::HealthLevel::Healthy,
            ) => crate::domain::models::HealthLevel::Healthy,
            _ => crate::domain::models::HealthLevel::Unknown,
        };

        HealthSummary {
            level: overall_level,
            metric,
            suggested_action: None,
        }
    }

    fn swap_tier(&self) -> SwapTier {
        SwapTier::Warm
    }

    /// Delegate to the builtin adapter — it owns the path resolution that the
    /// Write display diff has to match (Story 19.1 code review).
    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.builtin.workspace_root()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        #[cfg(feature = "a2a")]
        if tool_name == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME
            && self.team_proposal_tool.get().is_some()
        {
            return crate::adapters::a2a::team_proposal_tool::missing_invocation("direct execute");
        }
        if let Some((server_id, tool_name_inner)) =
            crate::adapters::mcp::tool_projection::parse_mcp_tool_name(tool_name)
        {
            let client = self
                .mcp_clients
                .iter()
                .find(|c| c.server_id() == server_id)
                .cloned()
                .ok_or_else(|| {
                    ToolError::NotFound(format!("MCP server '{server_id}' not in active profile"))
                })?;
            let state = client.state();
            if !matches!(
                state,
                McpConnectionState::Connected { .. } | McpConnectionState::Degraded { .. }
            ) && !client.reconnectable_after_expiry()
            {
                return Err(ToolError::NotFound(format!(
                    "MCP server '{server_id}' is not connected (state: {state:?})"
                )));
            }
            let seq = COMPOSITE_TOOL_ID_COUNTER.fetch_add(1, Ordering::SeqCst);
            let synthetic_id = format!("mcp-{}-{}", chrono::Utc::now().timestamp_millis(), seq);
            return self
                .dispatch_mcp_call(client, tool_name_inner, input, cancel, synthetic_id, None)
                .await;
        }
        if tool_name.starts_with("mcp__") {
            return Err(ToolError::NotFound("invalid MCP tool name".into()));
        }

        // Story 10.7 — route subagent capabilities to SubagentProvider::invoke().
        // No invocation here, so no restriction can be attached: both rail keys
        // are written `null`, overwriting anything the model supplied.
        if let Some((provider, capability_id)) = self.subagent_target(tool_name) {
            return self
                .invoke_subagent(
                    &provider,
                    &capability_id,
                    input,
                    cancel,
                    None,
                    None,
                    SubagentCallContext::NONE,
                )
                .await;
        }

        // Story 17.4b (R-D) — route a2a__<peer>__<skill> wire names to the A2A
        // provider, which drives the remote task lifecycle to terminal.
        #[cfg(feature = "a2a")]
        if let Some(a2a_provider) = self.a2a_provider.get()
            && let Some(id) = crate::domain::models::CapabilityId::from_a2a_wire_name(tool_name)
        {
            return a2a_provider
                .invoke(&id, input, cancel)
                .await
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()));
        }

        let mut input = input;
        if tool_name == "propose_plan" {
            crate::domain::models::DelegationRestrictions::write_to_rail(&mut input, None, None);
        }
        self.builtin.execute(tool_name, input, cancel).await
    }

    async fn execute_with_id(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
    ) -> Result<ToolResult, ToolError> {
        #[cfg(feature = "a2a")]
        if tool_name == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME
            && self.team_proposal_tool.get().is_some()
        {
            return crate::adapters::a2a::team_proposal_tool::missing_invocation(tool_use_id);
        }
        if let Some((server_id, tool_name_inner)) =
            crate::adapters::mcp::tool_projection::parse_mcp_tool_name(tool_name)
        {
            let client = self
                .mcp_clients
                .iter()
                .find(|c| c.server_id() == server_id)
                .cloned()
                .ok_or_else(|| {
                    ToolError::NotFound(format!("MCP server '{server_id}' not in active profile"))
                })?;
            return self
                .dispatch_mcp_call(
                    client,
                    tool_name_inner,
                    input,
                    cancel,
                    tool_use_id.to_string(),
                    progress_tx,
                )
                .await;
        }
        if tool_name.starts_with("mcp__") {
            return Err(ToolError::NotFound("invalid MCP tool name".into()));
        }

        // Story 10.7 — route subagent capabilities to SubagentProvider::invoke().
        // No invocation here, so no restriction can be attached: both rail keys
        // are written `null`, overwriting anything the model supplied.
        if let Some((provider, capability_id)) = self.subagent_target(tool_name) {
            return self
                .invoke_subagent(
                    &provider,
                    &capability_id,
                    input,
                    cancel,
                    None,
                    None,
                    SubagentCallContext::NONE,
                )
                .await;
        }

        // Story 17.4b (R-D) — route a2a__<peer>__<skill> wire names to the A2A
        // provider. Remote delegation does not stream local progress.
        #[cfg(feature = "a2a")]
        if let Some(a2a_provider) = self.a2a_provider.get()
            && let Some(id) = crate::domain::models::CapabilityId::from_a2a_wire_name(tool_name)
        {
            let _ = (tool_use_id, progress_tx);
            return a2a_provider
                .invoke(&id, input, cancel)
                .await
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()));
        }

        // No invocation here: a model-supplied rail on `propose_plan` is
        // overwritten with `null`, never trusted.
        let mut input = input;
        if tool_name == "propose_plan" {
            crate::domain::models::DelegationRestrictions::write_to_rail(&mut input, None, None);
        }
        self.builtin
            .execute_with_id(tool_name, tool_use_id, input, cancel, progress_tx)
            .await
    }
    /// Every tool this adapter routes (builtin, MCP, A2A, subagent) publishes through the
    /// builtin adapter's session store, so no route can show an oversized body first.
    async fn publish_result(
        &self,
        request: &crate::domain::models::ToolCallRequest,
        invocation: &crate::domain::models::ToolInvocation<'_>,
        provenance: crate::domain::models::ProvenanceTag,
        cancel: &CancellationToken,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        self.builtin
            .publish_result(request, invocation, provenance, cancel, result)
            .await
    }
    async fn execute_invocation(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::UnboundedSender<ToolProgressEvent>>,
        invocation: &crate::domain::models::ToolInvocation<'_>,
    ) -> Result<ToolResult, ToolError> {
        #[cfg(not(feature = "a2a"))]
        let _ = invocation;
        if tool_name == crate::adapters::rap::CONVERSATION_TOOL_NAME
            && let Some(tool) = self.conversation_tool.get()
        {
            let _ = (cancel, progress_tx);
            return tool.execute(tool_use_id, input).await;
        }
        if tool_name == crate::adapters::shared_room::ROOM_TOOL_NAME
            && let Some(tool) = self.room_tool.get()
        {
            let _ = (cancel, progress_tx);
            return tool
                .execute(
                    tool_use_id,
                    input,
                    invocation.route,
                    invocation.conversation_id,
                )
                .await;
        }
        if tool_name == crate::adapters::shared_room::WORK_TOOL_NAME
            && let Some(tool) = self.work_tool.get()
        {
            let _ = (cancel, progress_tx);
            return tool
                .execute(
                    tool_use_id,
                    input,
                    invocation.route,
                    invocation.conversation_id,
                )
                .await;
        }
        // These two read facts of their own turn from the invocation.
        if tool_name == crate::domain::models::tool_output::READ_TOOL_NAME
            || tool_name == "exit_plan_mode"
        {
            return self
                .builtin
                .execute_invocation(
                    tool_name,
                    tool_use_id,
                    input,
                    cancel,
                    progress_tx,
                    invocation,
                )
                .await;
        }
        #[cfg(feature = "a2a")]
        if tool_name == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME {
            if let Some(tool) = self.team_proposal_tool.get() {
                let _ = (cancel, progress_tx);
                return tool.execute(tool_use_id, input, invocation).await;
            }
        }
        #[cfg(feature = "a2a")]
        if let Some(a2a_provider) = self.a2a_provider.get()
            && let Some(id) = crate::domain::models::CapabilityId::from_a2a_wire_name(tool_name)
        {
            let _ = (tool_use_id, progress_tx);
            return a2a_provider
                .invoke_with_permission_resolution(
                    &id,
                    input,
                    cancel,
                    invocation.permission_resolution,
                )
                .await
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()));
        }
        if let Some((provider, capability_id)) = self.subagent_target(tool_name) {
            return self
                .invoke_subagent(
                    &provider,
                    &capability_id,
                    input,
                    cancel,
                    invocation.agent_restriction,
                    invocation.skill_restriction,
                    SubagentCallContext {
                        conversation_id: invocation.conversation_id,
                        parent_ctx_tokens: invocation.parent_ctx_tokens,
                        parent_trace: invocation.parent_trace,
                        parent_effort: invocation.parent_effort,
                        route: invocation.route,
                        background: invocation.background,
                    },
                )
                .await;
        }
        if tool_name == "propose_plan" {
            // Story 19.29 (R11): the plan carries the restrictions of the call
            // that proposed it. Both rail keys are written from THIS call's
            // invocation (null when absent), overwriting anything the model
            // supplied; the builtin adapter takes them before parsing.
            let mut input = input;
            crate::domain::models::DelegationRestrictions::write_to_rail(
                &mut input,
                invocation.agent_restriction,
                invocation.skill_restriction,
            );
            return self
                .builtin
                .execute_with_id(tool_name, tool_use_id, input, cancel, progress_tx)
                .await;
        }
        self.execute_with_id(tool_name, tool_use_id, input, cancel, progress_tx)
            .await
    }

    fn results_are_operator_private(&self, tool_name: &str) -> bool {
        // A worker's answer may quote what the operator told it in private: where the host
        // gates launches, the result of a launch is the operator's, not an observer's.
        self.subagent_target(tool_name)
            .is_some_and(|(provider, id)| id.tool == "task" && provider.launch_gate().is_some())
    }

    fn refusal_before_approval(
        &self,
        tool_name: &str,
        route: Option<crate::domain::models::turn::TurnRoute>,
    ) -> Option<String> {
        let (provider, id) = self.subagent_target(tool_name)?;
        if id.tool == "read_task_output" {
            return None;
        }
        provider
            .launch_gate()?
            .route_refusal(route)
            .map(|refusal| refusal.0)
    }

    async fn prepare_detach(&self) -> Result<TransitionState, TransitionError> {
        tracing::info!(
            server_count = self.mcp_clients.len(),
            "CompositeToolsetAdapter: preparing detach"
        );

        // Capture current server specs and states
        let state_map: std::collections::BTreeMap<String, McpConnectionState> = self
            .mcp_clients
            .iter()
            .map(|c| (c.server_id().to_string(), c.state()))
            .collect();

        let payload = serde_json::json!({
            "server_specs": &self.server_specs,
            "states": state_map,
        });

        // Shutdown non-persistent servers; leave persistent servers running
        for client in &self.mcp_clients {
            let is_persistent = self
                .server_specs
                .iter()
                .any(|s| s.id == client.server_id() && s.persistent);
            if !is_persistent {
                if let Err(e) = client.disconnect().await {
                    tracing::warn!(server = %client.server_id(), error = %e, "Failed to disconnect non-persistent MCP server during detach");
                }
            }
        }

        Ok(TransitionState {
            port_type: "tools",
            adapter_id: "composite".into(),
            version: 1,
            data: payload,
        })
    }

    async fn receive_state(&self, state: TransitionState) -> Result<(), TransitionError> {
        tracing::info!(
            server_count = self.mcp_clients.len(),
            "CompositeToolsetAdapter: receiving state"
        );

        let prev_specs: Vec<McpServerSpec> = state
            .data
            .get("server_specs")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        let _prev_states: std::collections::BTreeMap<String, McpConnectionState> = state
            .data
            .get("states")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        let _new_ids: std::collections::HashSet<&str> =
            self.mcp_clients.iter().map(|c| c.server_id()).collect();
        let prev_ids: std::collections::HashSet<&str> =
            prev_specs.iter().map(|s| s.id.as_str()).collect();

        // AC-9 3-way diff:
        // same-id → already connected (same spec) or needs reconnect (different spec)
        // old-only → already handled by prepare_detach (non-persistent shut down, persistent in pool)
        // new-only → connect eagerly
        for client in &self.mcp_clients {
            let id = client.server_id();
            if prev_ids.contains(id) {
                // Same id — check if spec changed
                let prev_spec = prev_specs.iter().find(|s| s.id == id);
                let current_spec = self.server_specs.iter().find(|s| s.id == id);
                let spec_changed = match (prev_spec, current_spec) {
                    (Some(p), Some(c)) => p != c,
                    _ => false,
                };

                if spec_changed {
                    tracing::info!(server = %id, "Spec changed — reconnecting MCP server");
                    let _ = client.disconnect().await;
                    let _ = client.connect().await;
                }
                // Same spec — server may be in warm pool or already connected via persistent flag
                // If not connected, attempt connection
                if !matches!(
                    client.state(),
                    McpConnectionState::Connected { .. } | McpConnectionState::Degraded { .. }
                ) {
                    let _ = client.connect().await;
                }
            } else {
                // New only — fully connect
                tracing::info!(server = %id, "Connecting new MCP server after profile switch");
                let _ = client.connect().await;
            }
        }

        Ok(())
    }

    async fn settle_commands(&self) -> usize {
        self.builtin.settle_commands().await
    }

    async fn post_transition_verify(&self) -> Result<(), TransitionError> {
        for client in &self.mcp_clients {
            let state = client.state();
            match &state {
                McpConnectionState::Connected { .. }
                | McpConnectionState::Connecting { .. }
                | McpConnectionState::Reconnecting { .. }
                | McpConnectionState::Degraded { .. } => {
                    // Acceptable states after transition
                }
                McpConnectionState::ConnectionFailed { last_error, .. } => {
                    tracing::warn!(
                        server = %client.server_id(),
                        error = %last_error,
                        "MCP server did not reconnect after profile switch — autocomplete will exclude its tools"
                    );
                }
                McpConnectionState::Unsupported { reason } => {
                    tracing::warn!(
                        server = %client.server_id(),
                        reason = %reason,
                        "Unsupported MCP server after profile switch"
                    );
                }
                McpConnectionState::NotConnected => {
                    // Not yet connected after lazy connect — acceptable
                }
            }
        }
        Ok(())
    }

    async fn set_execution_context(
        &self,
        conversation_id: String,
        checkpoint: CheckpointId,
        activation_depth: u8,
    ) {
        self.builtin
            .set_execution_context(conversation_id, checkpoint, activation_depth)
            .await;
    }
}

#[cfg(test)]
mod call_scope_tests {
    use super::*;
    use crate::domain::models::conversation_delivery::SessionIncarnation;
    use crate::domain::ports::{BackgroundHost, OwnedCall, OwnerKey, ParentRoute, WorkOrigin};

    fn call() -> OwnedCall {
        OwnedCall {
            owner: OwnerKey {
                tab: 0,
                conversation: "c".to_owned(),
                incarnation: SessionIncarnation::from_bytes([1; 16]),
            },
            grant: crate::domain::models::CapabilityToken::r1_root(
                crate::domain::models::AgentId::root(),
            ),
            restrictions: crate::domain::models::DelegationRestrictions::default(),
            session_cancel: CancellationToken::new(),
            parent_route: ParentRoute {
                provider_id: "anthropic".to_owned(),
                model: "m".to_owned(),
                acceptance: true,
            },
            origin: WorkOrigin::operator(),
        }
    }

    #[test]
    fn a_turn_with_foreign_material_reads_its_tasks_but_starts_none() {
        let host = BackgroundHost::ReadOnly {
            call: call(),
            reason: "foreign material",
        };
        // The owner's read of its own tasks' output carries its owner facts.
        let (owned, origin) = call_scope(Some(&host), "read_task_output", false).unwrap();
        assert!(owned.is_some() && origin.is_none());
        // A blocking `task` runs as in any turn without owner facts.
        let (owned, origin) = call_scope(Some(&host), "task", false).unwrap();
        assert!(owned.is_none() && origin.is_none());
        // A background launch is refused with the reason.
        let Err(ToolError::ExecutionFailed(why)) = call_scope(Some(&host), "task", true) else {
            panic!("a background launch is refused");
        };
        assert!(why.contains("foreign material"), "{why}");
    }

    #[test]
    fn an_ordinary_turn_keeps_every_other_answer() {
        let owned = BackgroundHost::Owned(call());
        assert!(call_scope(Some(&owned), "task", true).unwrap().0.is_some());
        let refused = BackgroundHost::Refused("no host");
        assert!(
            call_scope(Some(&refused), "task", false)
                .unwrap()
                .0
                .is_none()
        );
        assert!(call_scope(Some(&refused), "task", true).is_err());
        assert!(call_scope(None, "task", true).unwrap().0.is_none());
    }
}
